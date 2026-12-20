//! `POST`/`GET /api/gold/export/{mart}` — ADR 0010's Gold export to
//! Iceberg, triggered over HTTP.
//!
//! `POST` runs the export (read `{gold_source_schema}.{mart}` from
//! `ClickHouse`, append it to the Gold Iceberg table `{mart}` through
//! Lakekeeper — see `crate::gold_export`); `GET` reads the Gold Iceberg
//! table straight back through `iceberg-rust` and reports its row count
//! and format version, independent of whatever `POST` claimed — this is
//! the round-trip proof the acceptance test (`ops/gold_export/`) uses.
//!
//! This is a Rust/Phase-P6-only surface — no `TypeScript` route exists to
//! port, since the original backend never wrote Iceberg. The trigger this
//! build wires up is `dagster/dispar_orchestrate/gold_export.py`, the same
//! "Dagster calls the Rust API over HTTP" shape `routes::pipelines`
//! already uses in reverse (`lakehouse-api` calling Dagster) — here
//! Dagster is the caller.
//!
//! # Auth: same D4 shape as `/api/alerts/run`
//!
//! [`check_export_token`] mirrors `routes::alerts::check_run_token`
//! exactly: with `GOLD_EXPORT_RUN_TOKEN` configured, a matching
//! `x-run-token` header/`?token=` query param is required; with it unset,
//! only a `PrincipalId::Service` principal (the scheduler's own
//! credential) is let through — never a bare `RequiresAuth` pass, and
//! never unauthenticated. `POLICY_TABLE` still requires `RequiresAuth` as
//! the floor (see `crate::policy`), matching `/api/alerts/run`'s own
//! belt-and-suspenders shape.
//!
//! # This route's boot posture: no hard dependency on Lakekeeper being provisioned
//!
//! `docker-compose.yml`'s `lakehouse-api` service does not (any more) wait
//! on `lakekeeper-authz-init` finishing before it starts — this crate's
//! whole documented posture (`lakehouse_store::connect_lazy`,
//! `AppState::pg`'s doc comment) is that the process boots and serves
//! every route it can even when a dependency is down, degrading only the
//! routes that need it. [`export`]/[`read_back`] report the missing
//! precondition at REQUEST time instead: [`read_catalog_token`] returns
//! `503 Unavailable` with fixed text naming the env var (ADR 0011, via the
//! shared `crate::lakekeeper_token::read_token_file` helper — never the
//! token path or the raw io error) when Gold export has not been
//! provisioned on this deployment yet, rather than the whole process
//! refusing to start over one route's dependency.
//!
//! # Single-flight: concurrent exports of the SAME mart
//!
//! [`export`] acquires a per-mart lock (`AppState::gold_export_locks` —
//! `crate::gold_lock`) before doing anything else; a second concurrent
//! call for the SAME mart gets `409 Conflict` immediately rather than
//! racing the first (both would read `ClickHouse` and append to Iceberg,
//! duplicating every row). See [`export`]'s own doc comment for the
//! design tradeoff (409, not queueing).
//!
//! # Content Fingerprint & Cost (DATA-10, D5)
//!
//! `?ifChanged=true` skips export when the `ClickHouse` content fingerprint
//! (row count, wrapping 64-bit sum of `cityHash64(*)`, and schema hash)
//! matches the last successful export — and never when the mart's newest run
//! failed (`DATA-49`, QA `LH-DATA-1-01`). A full scan over a 5,000,000-row mart
//! (`GOLD_EXPORT_MAX_ROWS`) with 4 realistic columns (`UInt64`, `String`, `Float64`,
//! `DateTime`) measured 187 ms (0.187s) on `ClickHouse` 26.8 running on Linux
//! `x86_64` (7.9 GB RAM, 6 vCPUs).

use axum::Json;
use axum::extract::{Extension, Path, Query, State};
use axum::http::HeaderMap;
use lakehouse_auth::{Principal, PrincipalId};
use lakehouse_clickhouse::{ChClient, ChError};
use lakehouse_core::ApiError;
use lakehouse_core::ident::Ident;
use lakehouse_core::secret::SecretValue;
use lakehouse_iceberg::gold::PublishZone;
use lakehouse_store::gold_publication::{GoldPublication, SyncMode, SyncSchedule, SyncSetting};
use lakehouse_store::report_schedule::{Schedule, zone_is_known};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::audit_coverage;
use crate::error::ApiResult;
use crate::gold_export::{self, GoldExportError};
use crate::gold_export_history;
use crate::json::ApiJson;
use crate::state::AppState;
use crate::upstream_error;
use lakehouse_store::audit::NewAuditEvent;

impl From<GoldExportError> for ApiError {
    fn from(err: GoldExportError) -> Self {
        match err {
            GoldExportError::ClickHouse(e) => upstream_error::ch_error(&upstream_error::DATABASE, &e),
            // QA LH-DATA-1-01 (DATA-49): the batch text can hold a cell value
            // and the Arrow or Iceberg library's words, so it is classified
            // like an upstream failure — fixed sentence plus a reference —
            // instead of being stored or answered verbatim.
            GoldExportError::Batch(detail) => upstream_error::report(
                &upstream_error::PUBLISH_BATCH,
                upstream_error::Class::Failed,
                &detail,
            )
            .into_api_error(upstream_error::FailedAs::Unprocessable),
            GoldExportError::UnsupportedColumn { .. }
            // The mart is over `GOLD_EXPORT_MAX_ROWS` — a well-formed
            // request against real (too-large) data, same "caller's input,
            // not our outage" shape as the other `Unprocessable` variants,
            // not a 500: the fix is retrying with a smaller mart or a
            // deliberately raised cap, not anything server-side.
            | GoldExportError::RowCapExceeded { .. }
            // DATA-6 D7: the target table is another mart's latest-copy
            // table. It joins the same 422 group for the same reason: its
            // `Display` is this repo's own fixed sentence (naming the
            // mart, no upstream words), so the fix is renaming the mart,
            // not anything server-side.
            | GoldExportError::TargetIsLatestCopy { .. }
            // WS7 item D2: `err.to_string()` is safe here — the inner
            // string is already `policy_engine::enforcement_error_message`'s
            // own fixed, non-leaking text (`export_batch_sql` never wraps
            // the raw Postgres/sqlparser error), matching AGENTS.md rule 4.
            | GoldExportError::PolicyRefused(_) => Self::Unprocessable(err.to_string()),
            // GOV-7 D5: a table the owner may not read travels as the answer
            // itself — the tenant gate's own 404 and sentence (D2).
            GoldExportError::PolicyTableRefused(refusal) => refusal,
            // SEC-50: the tenant gate's own error travels as it is, so
            // the caller sees the status the gate would have answered
            // (its fixed sentence, never an upstream text).
            GoldExportError::TenantGateRefused(gate) => gate,
            // SEC-11: the Iceberg writer's text (catalog URLs, object keys)
            // goes to the log under a reference, not into the body.
            GoldExportError::Iceberg(e) => {
                upstream_error::internal_error(&upstream_error::CATALOG, &e)
            }
        }
    }
}

/// Query parameters shared by `POST`/`GET /api/gold/export/{mart}`.
#[derive(Debug, Deserialize, Default)]
pub struct ExportQuery {
    /// Shared token, as a query-string fallback to the `x-run-token`
    /// header — same shape as `routes::alerts::RunQuery::token`.
    token: Option<String>,
    /// DATA-1 task 4: `?ifChanged=true` skips the export when the mart
    /// provably has not changed since its last successful export (see
    /// [`if_changed_skip_reason`]). Any other value is treated as absent
    /// (booleans are parsed with `== "true"`), so the console's manual
    /// trigger — which sends nothing — can never accidentally skip.
    #[serde(rename = "ifChanged")]
    if_changed: Option<String>,
    /// DATA-65: which publication zone this request addresses. `None`
    /// means Gold, so every pre-DATA-65 URL is unchanged.
    zone: Option<String>,
    /// DATA-66 (PR #742 CI fix): `?requireEnabled=true` is sent by
    /// `iceberg_sync_job` so a run that waited in the queue after an
    /// administrator switched publishing off — or moved the table to
    /// `manual` — skips honestly instead of publishing behind that choice's
    /// back. Manual "Publish now" and `GOLD_EXPORT_MARTS` runs omit it.
    #[serde(rename = "requireEnabled")]
    require_enabled: Option<String>,
}

/// DATA-65: parse an optional `?zone=` into a [`PublishZone`], with a
/// fixed, non-echoing `400` for anything else (AGENTS.md rule 4: an
/// upstream or caller-supplied string never reaches a response). The
/// `serving` alias is accepted for consistency with BLD-19.
///
/// # Errors
///
/// Returns [`ApiError::BadRequest`] with a fixed sentence for an
/// unrecognised zone.
fn parse_zone(raw: Option<&str>) -> Result<PublishZone, ApiError> {
    match raw {
        None => Ok(PublishZone::Gold),
        Some(value) => PublishZone::parse(value).ok_or_else(|| {
            ApiError::BadRequest("invalid zone: expected one of silver, gold or serving".to_owned())
        }),
    }
}

/// DATA-65: the single-flight key for one publication. Silver and Gold
/// marts with the same bare name are different publications and publish
/// concurrently; two exports of the same pair still collide.
fn zone_lock_key(zone: PublishZone, mart: &str) -> String {
    format!("{}:{mart}", zone.namespace_name())
}

/// DATA-10 review SHOULD-FIX 2 / DATA-10 / DATA-1: `?ifChanged=true` skip decision.
///
/// Pure function so the outcomes are unit-tested without any server.
/// Skips when the current fingerprint equals the fingerprint on the newest
/// successful export run. Anything unknown (no successful export yet, empty
/// stored fingerprint from a pre-DATA-10 run, no active mart fingerprint)
/// exports: a stale open-format copy is the worse outcome, so uncertainty fails
/// toward publishing.
///
/// `DATA-49` (QA `LH-DATA-1-01`): `newest_run_failed` is a fourth such doubt and
/// wins over a matching fingerprint. The comparison is against the last
/// *successful* run, so after a failure on an unchanged mart every scheduled run
/// would be skipped and the card would say "Last publish failed" until someone
/// pressed Publish now — and a run that failed between batches also leaves a
/// partial newest copy. A failed newest run therefore always publishes.
fn if_changed_skip_reason(
    current_fp: Option<&str>,
    last_fp: Option<&str>,
    last_exported_ms: Option<i64>,
    newest_run_failed: bool,
) -> Option<String> {
    if newest_run_failed {
        return None;
    }
    let current = current_fp?;
    let last = last_fp?;
    if current.is_empty() || last.is_empty() || current != last {
        return None;
    }
    let since = last_exported_ms
        .and_then(millis_to_rfc3339)
        .or_else(|| last_exported_ms.map(|ms| format!("unix ms {ms}")))
        .unwrap_or_else(|| "last export".to_string());
    Some(format!("unchanged since {since}"))
}

/// The skipped-response body `POST` returns when `?ifChanged=true` found
/// nothing to do: `200`, explicitly `skipped`, with the reason the
/// decision produced. Deliberately NOT an export record — see
/// [`export`]'s "Skip" doc section.
fn skipped_body(reason: &str) -> Value {
    json!({ "skipped": true, "reason": reason })
}

/// The freshness reads behind `?ifChanged=true`: `Some(reason)` to skip with,
/// `None` to export. A failed read is a classified [`ApiError`], not a silent
/// skip — a scheduler that cannot MEASURE must not treat the mart as quiet.
///
/// `DATA-49` (QA `LH-DATA-1-01`): the newest run of any status is read first. A
/// failed newest run answers `None` without the successful-run read, because a
/// failure is reason enough to publish (see [`if_changed_skip_reason`]).
async fn unchanged_since_last_export_reason(
    state: &AppState,
    mart: &str,
    zone: PublishZone,
    current_fingerprint: Option<&str>,
) -> Result<Option<String>, ApiError> {
    let zone_name = zone.namespace_name();
    let newest = gold_export_history::last_export_run_for_zone(&state.clickhouse, mart, zone_name)
        .await
        .map_err(|e| upstream_error::ch_error(&upstream_error::DATABASE, &e))?;
    let newest_failed = newest.as_ref().is_some_and(|run| run.status == "failed");
    if newest_failed {
        return Ok(None);
    }
    let last_export =
        gold_export_history::last_success_export_for_zone(&state.clickhouse, mart, zone_name)
            .await
            .map_err(|e| upstream_error::ch_error(&upstream_error::DATABASE, &e))?;
    let last_fp = last_export.as_ref().map(|e| e.content_fingerprint.as_str());
    let last_started_ms = last_export.as_ref().and_then(|e| e.started_at_ms);
    Ok(if_changed_skip_reason(
        current_fingerprint,
        last_fp,
        last_started_ms,
        newest_failed,
    ))
}

/// See the module doc comment's "Auth" section. Two independent ways to
/// pass, checked in this order:
///
/// 1. **`gold:export` permission, unconditionally.** A principal (human or
///    service) holding this permission — e.g. Platform Admin's seeded
///    `*:*` role, or a narrower role an operator has explicitly granted it
///    — passes regardless of whether `GOLD_EXPORT_RUN_TOKEN` is
///    configured. This is what lets the console's "Export now" button
///    (WS6) work in every deployment, including ones that configure a
///    shared token for the Dagster schedule — D4 (`CHANGELOG.md`:
///    "`/api/alerts/run` now fails closed (401) when `ALERTS_RUN_TOKEN` is
///    unset, instead of allowing unauthenticated calls") forbids
///    fail-open when a token is unset; it does not require that a
///    configured token become the only accepted credential once one
///    exists — an explicitly permissioned session is exactly the kind of
///    caller this floor exists to let through, not turn away.
/// 2. **The configured shared token, if `GOLD_EXPORT_RUN_TOKEN` is set.**
///    Unchanged from before this permission fallback existed: a wrong or
///    missing token here is always `401`, whether or not the caller holds
///    any permission at all.
///
/// 3. **QA LH-DATA-1-02 (plan D6): a signed-in person who presented no
///    token is `403`, not `401`.** In the configured-token branch, a
///    `PrincipalId::User` without `gold:export` that sent no token (header
///    and query both absent) is forbidden: they are signed in, and the
///    console reads every `401` as an expired session, which sent an Analyst
///    opening a Gold table page into a `/login` loop. A token that is
///    presented and wrong stays `401`. Nobody gets in who did not before.
///
/// With neither set, only a `PrincipalId::Service` principal is let
/// through (`503` otherwise) — unchanged from before this task.
fn check_export_token(
    configured: Option<&str>,
    header_token: Option<&str>,
    query_token: Option<&str>,
    principal: Option<&Principal>,
) -> Result<(), ApiError> {
    if let Some(p) = principal
        && p.has("gold:export")
    {
        return Ok(());
    }
    if let Some(need) = configured {
        let presented = header_token.or(query_token);
        return if presented == Some(need) {
            Ok(())
        } else if presented.is_none()
            && matches!(principal, Some(p) if matches!(p.id, PrincipalId::User(_)))
        {
            // QA LH-DATA-1-02 (plan D6): signed in, no token, no gold:export.
            // `PermissionDenied`, not `Forbidden`: the latter's fixed body is
            // `embedding_disabled`, which would mislabel this 403.
            Err(ApiError::PermissionDenied("gold:export".to_owned()))
        } else {
            Err(ApiError::unauthorized())
        };
    }
    match principal {
        // Unchanged: the scheduled Dagster trigger's own service identity
        // always passes even with no explicit scope, same posture as
        // before this task.
        Some(p) if matches!(p.id, PrincipalId::Service(_)) => Ok(()),
        _ => Err(ApiError::Unavailable(
            "gold export is not configured: set GOLD_EXPORT_RUN_TOKEN, call with a service \
             identity credential, or use a session with the gold:export permission"
                .to_owned(),
        )),
    }
}

/// `SEC-66`: the read-only Gold routes accept `gold:read` where
/// [`check_export_token`] used to demand `gold:export`. The shared-token
/// match and the service-identity fallback are delegated to that guard
/// unchanged, so the scheduler's `x-run-token` path and the no-token
/// service path behave exactly as before. The WRITE route still calls
/// [`check_export_token`] directly: `gold:read` must never open an export.
fn check_gold_read_token(
    configured: Option<&str>,
    header_token: Option<&str>,
    query_token: Option<&str>,
    principal: Option<&Principal>,
) -> Result<(), ApiError> {
    if principal.is_some_and(|p| p.has("gold:read")) {
        return Ok(());
    }
    check_export_token(configured, header_token, query_token, principal)
}

/// Reads the `gold-export` principal's Lakekeeper bearer token from
/// [`crate::config::Config::lakekeeper_gold_export_token_file`].
///
/// Thin, Gold-specific wrapper over the shared
/// [`crate::lakekeeper_token::read_token_file`] helper (WS2 task A0
/// generalized this function rather than copying it for the new
/// `lakehouse-api-reader` principal — AGENTS.md rule 4). No token refresh:
/// the file is re-read on every call, so a re-minted token is picked up on
/// the next call, but nothing proactively re-mints one before its 30-day
/// expiry (ADR 0011's known gap).
///
/// # Errors
///
/// Returns [`ApiError::Unavailable`] with fixed text naming only the
/// purpose and `LAKEKEEPER_GOLD_EXPORT_TOKEN_FILE` if the file cannot be
/// read (Gold export is not provisioned on this deployment — see ADR
/// 0011: the `gold-export` principal's token is minted by `ops/oidc-mock`
/// at compose bring-up onto a volume this service must have mounted). The
/// path and the io error are logged, never returned to the caller.
///
/// `pub(crate)` (not private) so `routes::ai::tools::gold` (T2.4 of the
/// copilot-operations-handover plan) can read the SAME token this route
/// reads, rather than a second copy of this file-read — see that module's
/// doc comment for why the copilot tool calls this directly instead of
/// going through [`export`]/[`read_back`]'s [`check_export_token`] guard.
pub(crate) async fn read_catalog_token(path: &str) -> Result<SecretValue, ApiError> {
    crate::lakekeeper_token::read_token_file(
        path,
        "gold-export",
        "LAKEKEEPER_GOLD_EXPORT_TOKEN_FILE",
    )
    .await
}

/// `SEC-50` R4: whose reach the Gold export is measured against.
///
/// A signed-in PERSON reads the shared catalog as themselves: their own
/// tenant must own it, exactly as in Query Studio. A service identity and
/// the shared run token are jobs with no user, and they act as the tenant
/// that owns the shared catalog (`SEC-50` D3).
///
/// One place, so the route and the copilot's tool pick the same actor
/// (`AGENTS.md` rule 4).
pub(crate) fn gold_export_gate_actor<'a>(
    principal: Option<&'a Principal>,
    headers: &'a HeaderMap,
) -> crate::routes::query::GateActor<'a> {
    match principal {
        // A job with no user: the scheduled export, the run token.
        None => crate::routes::query::GateActor::CatalogTenant,
        // A service identity: a job with no user either.
        Some(principal) if matches!(principal.id, PrincipalId::Service(_)) => {
            crate::routes::query::GateActor::CatalogTenant
        }
        // A signed-in person: their own tenant, the `X-Tenant` header
        // narrowing it exactly as it does everywhere else.
        Some(principal) => crate::routes::query::GateActor::Caller { principal, headers },
    }
}

/// `SEC-50`: the name the export reads the mart under, and the tenant
/// gate on it.
///
/// The export reads the SHARED catalog, so the gate asks whose reach
/// covers it: a signed-in person's own tenant, or the catalog's own
/// tenant for a job with no user (`SEC-50` R4, D3). A deployment that
/// holds several tenants and names no catalog tenant has no tenant whose
/// reach covers the shared catalog, and the export is refused — before the
/// fingerprint, which is the export's first read.
///
/// `export_mart` asks the same gate for the rows it reads, so a caller
/// that reaches the export through another path (the copilot's tool) is
/// gated there too.
///
/// # Errors
///
/// The gate's own errors: 422 with the fixed sentence of
/// [`crate::routes::query::JOB_NEEDS_CATALOG_TENANT`] for a deployment
/// with several tenants and no catalog tenant; 404 with the gate's table
/// sentence for a person whose tenant does not own the shared catalog; 503
/// with the shared catalog's own sentence for a deployment that cannot say
/// how many tenants it holds (`SEC-50` R5, amended: a job with no user in
/// a deployment with no database to count in).
async fn gated_source_table(
    state: &AppState,
    mart: &str,
    actor: crate::routes::query::GateActor<'_>,
    zone: PublishZone,
) -> Result<String, ApiError> {
    let source_table = format!(
        "{}.`{}`",
        zone.source_ch_schema(&state.config.gold_source_schema),
        mart
    );
    crate::routes::query::gate_statement(
        state,
        &gold_export::mart_count_sql(&source_table),
        &sqlparser::dialect::ClickHouseDialect {},
        actor,
    )
    .await?;
    Ok(source_table)
}

/// DATA-66 (PR #742 CI fix): when an automatic `iceberg_sync_job` run sends
/// `?requireEnabled=true`, verify the live publication row is still enabled
/// and not `manual` so a run queued before publishing was turned off exits
/// as a clean skip instead of publishing behind that choice's back.
///
/// # Errors
///
/// Returns `503` if `Postgres` is not configured or a classified database
/// error if the publication lookup fails.
async fn automatic_export_skip(
    state: &AppState,
    query: &ExportQuery,
    zone: PublishZone,
    mart: &Ident,
) -> Result<Option<Value>, ApiError> {
    if query.require_enabled.as_deref() != Some("true") {
        return Ok(None);
    }
    let pool = pool(state)?;
    let publication =
        lakehouse_store::gold_publication::get_in_zone(pool, zone.namespace_name(), mart.as_str())
            .await?;
    let reason = match publication.as_ref() {
        None | Some(GoldPublication { enabled: false, .. }) => Some("publishing_off"),
        Some(row) if row.sync_mode == SyncMode::Manual => Some("manual"),
        Some(_) => None,
    };
    Ok(reason.map(|r| json!({ "skipped": true, "reason": r })))
}

/// `POST /api/gold/export/{mart}` — run the export.
///
/// # Skip: `?ifChanged=true` (DATA-1 task 4, DATA-10)
///
/// DATA-10 review SHOULD-FIX 2: With that parameter, a mart whose current
/// content fingerprint (`count()`, wrapping 64-bit sum of `cityHash64(*)`,
/// and column schema hash) matches the fingerprint stored on its last
/// successful export is skipped: `200` with `{"skipped": true,
/// "reason": "unchanged since <rfc3339>"}`, and NOTHING else happens —
/// no export, no `console.gold_export_run` row, no Iceberg snapshot.
/// Unlike the earlier part-modification timestamp check, the content
/// fingerprint does not false-export on table rewrites that leave row
/// content identical (such as `OPTIMIZE TABLE FINAL` or `EXCHANGE TABLES`).
/// This is what the scheduler sends so a quiet mart costs reading the
/// last export history and one fingerprint query. Unknown facts never
/// skip (see [`if_changed_skip_reason`]); the console's manual trigger
/// does not send the parameter at all. A mart whose newest run FAILED is
/// never skipped, even when its fingerprint matches the last success: the
/// card would otherwise say "Last publish failed" until someone pressed
/// Publish now, and a run that failed between batches leaves a partial
/// newest copy (`DATA-49`, QA `LH-DATA-1-01`).
///
/// # Single-flight: only one export of a given mart runs at a time
///
/// A per-mart lock (`AppState::gold_export_locks` — see
/// `crate::gold_lock`'s module doc comment) is acquired before anything
/// else happens. If a second call for the SAME mart arrives while the
/// first is still running, this returns `409 Conflict` immediately rather
/// than letting both calls read `ClickHouse` and append to Iceberg — two
/// concurrent exports of the same mart would each append the mart's
/// current rows, duplicating them in the target table (`GoldTable::append`
/// has no dedup). A DIFFERENT mart is unaffected — the lock is keyed by
/// mart name.
///
/// # What is recorded (`DATA-56`, #484 review R4)
///
/// The history table is the card's source of truth, so a publish that fails
/// has to leave a run there — otherwise a mart whose every publish fails before
/// the copy starts stays "Up to date" or "Out of date" for ever (#484 review R4,
/// `DATA-56`). After the caller is authenticated and allowed and the mart
/// is shown to be theirs, every failure is recorded: the content fingerprint
/// read, the `?ifChanged=true` history read, the catalog token file, and the
/// export itself. A failure of the content fingerprint or the history read, both
/// of which happen BEFORE the per-mart lock, is recorded only when no publish of
/// that mart is in flight (review round 1, R3): otherwise its row, newer than the
/// running publish's, would hide that publish's result — the rule the `409`
/// follows. A refusal records nothing: `401`/`403`/`503` from
/// [`check_export_token`], `400` for a mart name that is not an identifier, the
/// tenant gate's `404`/`422`/`503`, and the `409` of a publish already in
/// flight (that publish records its own run, and a row for the turned-away call
/// would be newer and hide its result). A name that is not a table is not
/// refused — it goes on and fails where it fails today (D23). The row's
/// sentence is the sentence the response carries ([`stored_error`]), never
/// upstream text. When the database that keeps the history is the thing that
/// failed, nothing can be recorded: the write is best-effort and the caller
/// gets the failure it already had.
///
/// # Errors
///
/// Returns 401/503 from [`check_export_token`], `409` if an export of the
/// SAME mart is already in flight, 422 with the tenant gate's fixed
/// sentence when the deployment holds several tenants and names no
/// catalog tenant (`SEC-50`), 404 with the gate's own table sentence for
/// a signed-in person whose tenant does not own the shared catalog
/// (`SEC-50`; PR #281 review round 2 NIT), 503 if the Lakekeeper token
/// cannot be read, 422 for an unsupported source column, a source mart
/// over `GOLD_EXPORT_MAX_ROWS`, or a bad `ClickHouse` query, or 500 for
/// an Iceberg catalog/write failure.
pub async fn export(
    State(state): State<AppState>,
    Path(mart): Path<String>,
    headers: HeaderMap,
    Query(query): Query<ExportQuery>,
    principal: Option<Extension<Principal>>,
) -> ApiResult<ApiJson<Value>> {
    crate::routes::support::require_full_install(&state)?;

    let header_token = headers.get("x-run-token").and_then(|v| v.to_str().ok());
    check_export_token(
        state.config.gold_export_run_token.as_deref(),
        header_token,
        query.token.as_deref(),
        principal.as_ref().map(|Extension(p)| p),
    )?;

    let zone = parse_zone(query.zone.as_deref())?;
    let mart_ident =
        Ident::new(&mart).map_err(|e| ApiError::BadRequest(format!("invalid mart: {e}")))?;

    // SEC-50: the export reads the SHARED catalog, so the gate asks
    // whose reach covers it — a signed-in person's own tenant, or the
    // catalog's own tenant for a job with no user (R4, D3). The gate runs
    // BEFORE the first read of the mart — the fingerprint below is that
    // read — so a deployment that holds several tenants and names no
    // catalog tenant refuses the export before anything reaches
    // `ClickHouse`. DATA-65: the statement names the zone's source table
    // (`silver.<mart>` for Silver), so the gate measures the same table
    // the export actually reads.
    let actor = gold_export_gate_actor(principal.as_ref().map(|Extension(p)| p), &headers);
    let source_table = gated_source_table(&state, mart_ident.as_str(), actor, zone).await?;

    if let Some(body) = automatic_export_skip(&state, &query, zone, &mart_ident).await? {
        return Ok(ApiJson(body));
    }

    let triggered_by = triggered_by(principal.as_ref().map(|Extension(p)| p));

    // #484 review R4 (DATA-56): from here on the caller is
    // authenticated and allowed and the mart is shown to be theirs, so every
    // failure below is a failed publish and is recorded as one.
    let attempt = Attempt::open(&state, mart_ident.as_str(), &triggered_by, zone).await?;

    // DATA-10 review SHOULD-FIX 1 / DATA-10 D2: The fingerprint is computed before
    // the export reads rows, and written on the history row of that export.
    let current_fingerprint = read_content_fingerprint(&attempt).await?;

    // DATA-10 / DATA-1 task 4 — `?ifChanged=true`: a proven-unchanged mart is
    // skipped BEFORE the single-flight lock is taken (a skip holds
    // nothing, writes no `console.gold_export_run` row, and commits no
    // snapshot — the response is the only trace). Unknown facts export, per
    // [`if_changed_skip_reason`].
    if query.if_changed.as_deref() == Some("true")
        && let Some(body) = attempt.skip_body(current_fingerprint.as_deref()).await?
    {
        return Ok(ApiJson(body));
    }

    // Held for the rest of this handler (dropped explicitly below, before
    // the latest-copy launch — see this function's "Single-flight" doc
    // section above for why acquiring it is the very first thing done
    // after validating the mart name. A `409` here records NO run
    // (DATA-56): the publish that holds the lock records its own row, and
    // a row written by the call it turned away would be newer and hide
    // that result.
    // DATA-65: the lock is keyed by (zone, mart), so `silver.orders` and
    // `serving.orders` can publish concurrently, while two exports of the
    // same publication still answer 409.
    let lock_key = zone_lock_key(zone, mart_ident.as_str());
    let export_guard = state
        .gold_export_locks
        .try_acquire(&lock_key)
        .await
        .map_err(|_| {
            ApiError::Conflict(format!(
                "export for mart {:?} is already running; wait for it to finish before retrying",
                mart_ident.as_str()
            ))
        })?;

    let token = attempt
        .catalog_token(current_fingerprint.as_deref())
        .await?;
    let iceberg_config = gold_export::iceberg_config(
        state.config.lakekeeper_catalog_uri.clone(),
        state.config.lakekeeper_warehouse.clone(),
        Some(token),
    );

    // WS7 item D2: `export_mart`'s per-batch query goes through the same
    // `sql_rewrite::enforce` Query Studio/dashboards use. `principal`
    // being `None` here means the call authenticated purely via the
    // `x-run-token`/`?token=` shared secret (`check_export_token` above,
    // matching `GOLD_EXPORT_RUN_TOKEN` with no principal at all) — a
    // genuine service-identity trigger with no role membership, mapped to
    // `roles: &[]`/`PlaceholderValues::none()` (a `PolicyCondition` can
    // never target an empty-`roles` subject, WS7 item A3, so this never
    // silently resolves to "no obligations" for a REAL principal — see
    // this route's own doc comment on `check_export_token`'s three
    // distinct authentication shapes). A `Some(principal)` (human session
    // holding `gold:export`, or the scheduler's own `Service` principal)
    // always uses that principal's real `role_names`/id/tenant ids.
    let roles: Vec<String> = principal
        .as_ref()
        .map_or_else(Vec::new, |Extension(p)| p.role_names.clone());
    let placeholders = principal.as_ref().map_or_else(
        crate::sql_rewrite::PlaceholderValues::none,
        |Extension(p)| crate::sql_rewrite::PlaceholderValues {
            principal_id: Some(p.id.uuid().to_string()),
            principal_tenant_ids: p.tenant_ids.iter().map(ToString::to_string).collect(),
        },
    );
    let obligations = crate::policy_engine::PolicyEngineObligations::from_state(&state);

    let started_at = time::OffsetDateTime::now_utc();
    let export_result = gold_export::export_mart_for_zone(
        &state,
        actor,
        &state.clickhouse,
        &iceberg_config,
        &source_table,
        mart_ident.as_str(),
        state.config.gold_export_max_rows,
        state.config.gold_export_batch_size,
        &roles,
        &placeholders,
        &obligations,
        zone,
    )
    .await;
    let finished_at = time::OffsetDateTime::now_utc();
    // QA LH-DATA-1-01 (DATA-49): one conversion, before the row is stored, so
    // the history row and the response carry the same classified sentence and
    // the same reference. `GoldExportError`'s `Display` is the log's only.
    let export_result = export_result.map_err(ApiError::from);

    record_export_history(
        &state,
        mart_ident.as_str(),
        zone,
        &triggered_by,
        started_at,
        finished_at,
        current_fingerprint.as_deref().unwrap_or(""),
        export_result.as_ref(),
    )
    .await;

    let result = export_result?;

    // DATA-6 D6: a publish that wrote rows is followed by one
    // `gold_latest_copy_job` run for this mart. The single-flight lock is
    // released BEFORE the launch (the launch is a best-effort follow-up
    // to a publish that already succeeded; the next publish must not
    // queue behind an orchestrator round trip it does not need).
    drop(export_guard);

    Ok(ApiJson(json!({
        "namespace": result.namespace,
        "table": result.table,
        "formatVersion": result.format_version,
        "rowsExported": result.rows_exported,
        "snapshotId": snapshot_id_json(result.snapshot_id),
        "exportedAt": result.exported_at_ms.and_then(millis_to_rfc3339),
        // DATA-6 M2: the ONE stamp this publish wrote on every row, so
        // "the rows of this publish" are addressable; microseconds are
        // kept because two publishes can fall in one second.
        "copyExportedAt": result
            .copy_exported_at_micros
            .and_then(crate::gold_latest_copy::micros_to_rfc3339),
        // DATA-65: the explicit zone alongside the namespace, so a
        // caller never has to infer it from a string that used to be
        // hardcoded to "gold".
        "zone": zone.namespace_name(),
        "latestCopy": latest_copy_answer(&state, mart_ident.as_str(), zone, &result).await,
    })))
}

/// `POST /api/gold/export/{mart}/after-write?zone=` — the authored
/// pipeline's ask (`DATA-66` D7): its write is done, so sync this one
/// publication now if its mode says so.
///
/// The answer is always `200`, with `launched`/`reason`/`runId`, because
/// nothing here may fail the pipeline that asked (`DATA-66` D3): the
/// `ClickHouse` write already happened, and the watcher's `change` key
/// will sync it if this launch does not. `reason` is `publishing_off`
/// (no row, or switched off), `scheduled`, `manual`, or `not_started`
/// (the orchestrator refused or could not be reached — the upstream text
/// goes to the log under a reference id, never into the body; D11).
///
/// The launch is the per-table [`crate::iceberg_sync::ICEBERG_SYNC_JOB`]
/// with the `pipeline` trigger, so it exports and trims one `(zone, mart)`
/// and carries the tag `dagster.yaml` limits to one run per table (D6).
///
/// The pair is `RequiresAuth` in `POLICY_TABLE` plus
/// [`check_export_token`] here — the same two layers as the export WRITE
/// it stands beside (D10).
///
/// # Errors
///
/// Returns 401/503 from [`check_export_token`], 400 for an invalid zone
/// or mart, the tenant gate's own 404/422/503 (`SEC-50`), or a classified
/// store failure. A launch failure is never an error status (D11).
pub async fn after_write(
    State(state): State<AppState>,
    Path(mart): Path<String>,
    headers: HeaderMap,
    Query(query): Query<ExportQuery>,
    principal: Option<Extension<Principal>>,
) -> ApiResult<ApiJson<Value>> {
    crate::routes::support::require_full_install(&state)?;

    let header_token = headers.get("x-run-token").and_then(|v| v.to_str().ok());
    check_export_token(
        state.config.gold_export_run_token.as_deref(),
        header_token,
        query.token.as_deref(),
        principal.as_ref().map(|Extension(p)| p),
    )?;

    let zone = parse_zone(query.zone.as_deref())?;
    let mart_ident =
        Ident::new(&mart).map_err(|e| ApiError::BadRequest(format!("invalid mart: {e}")))?;

    // The same tenant gate the export makes, so a caller that may not
    // read the mart cannot ask for its publish either (`SEC-50` R4).
    let actor = gold_export_gate_actor(principal.as_ref().map(|Extension(p)| p), &headers);
    gated_source_table(&state, mart_ident.as_str(), actor, zone).await?;

    let pool = pool(&state)?;
    let publication = lakehouse_store::gold_publication::get_in_zone(
        pool,
        zone.namespace_name(),
        mart_ident.as_str(),
    )
    .await
    .map_err(ApiError::from)?;
    let reason = match publication.as_ref() {
        None | Some(GoldPublication { enabled: false, .. }) => Some("publishing_off"),
        Some(row) => match row.sync_mode {
            SyncMode::Scheduled => Some("scheduled"),
            SyncMode::Manual => Some("manual"),
            SyncMode::OnUpdate => None,
        },
    };
    if let Some(reason) = reason {
        return Ok(ApiJson(json!({
            "launched": false,
            "reason": reason,
            "runId": null,
        })));
    }

    let config = crate::iceberg_sync::run_config(
        zone,
        mart_ident.as_str(),
        crate::iceberg_sync::TRIGGER_PIPELINE,
    );
    let target = crate::iceberg_sync::target_tag_value(zone, mart_ident.as_str());
    let tags = [
        (
            crate::iceberg_sync::ICEBERG_SYNC_TARGET_TAG,
            target.as_str(),
        ),
        (
            crate::iceberg_sync::ICEBERG_SYNC_TRIGGER_TAG,
            crate::iceberg_sync::TRIGGER_PIPELINE,
        ),
    ];
    match state
        .dagster
        .launch_run_with_config_and_tags(crate::iceberg_sync::ICEBERG_SYNC_JOB, &config, &tags)
        .await
    {
        Ok(outcome) if outcome.failure.is_none() => Ok(ApiJson(json!({
            "launched": true,
            "reason": null,
            "runId": outcome.run_id,
        }))),
        Ok(outcome) => {
            // The typed outcome carries no upstream text (the Dagster
            // client logs that at its boundary), so the fixed label is
            // the honest whole of what this site knows.
            tracing::warn!(
                mart = mart_ident.as_str(),
                job = crate::iceberg_sync::ICEBERG_SYNC_JOB,
                failure = outcome
                    .failure
                    .map_or("refused", lakehouse_dagster::LaunchFailure::as_str),
                "DATA-66: the orchestrator refused the sync launch; the watcher retries"
            );
            Ok(ApiJson(json!({
                "launched": false,
                "reason": "not_started",
                "runId": null,
            })))
        }
        Err(err) => {
            // D11: the raw transport text goes to the log under a
            // reference id, never into the answer (`SEC-11`).
            crate::upstream_error::report(
                &crate::upstream_error::SERVICE,
                crate::upstream_error::Class::Failed,
                &err,
            );
            Ok(ApiJson(json!({
                "launched": false,
                "reason": "not_started",
                "runId": null,
            })))
        }
    }
}

/// The `latestCopy` field of [`export`]'s answer (D6, D13): the launched
/// job's table name and status, or `null` when this publish wrote no
/// copy (a zero-row publish — nothing to copy, and the field says so,
/// rather than pretending a run was queued). The launch is best-effort:
/// its own failure is recorded and answered as `"not_started"`, never
/// propagated into the publish's answer.
async fn latest_copy_answer(
    state: &AppState,
    mart: &str,
    zone: PublishZone,
    result: &gold_export::GoldExportResult,
) -> Value {
    let (true, Some(copy_micros)) = (result.rows_exported > 0, result.copy_exported_at_micros)
    else {
        return Value::Null;
    };
    let request = crate::gold_latest_copy::LatestCopyRequest {
        zone,
        mart,
        table: &result.table,
        copy_exported_at_micros: copy_micros,
        rows: u64::try_from(result.rows_exported).unwrap_or(u64::MAX),
    };
    let status = crate::gold_latest_copy::launch(&state.dagster, &state.clickhouse, &request).await;
    json!({
        "table": format!(
            "{}.{}",
            zone.namespace_name(),
            lakehouse_iceberg::gold::latest_table_name(&result.table)
        ),
        "status": status,
    })
}

/// Best-effort history write for one finished export attempt: at most one row
/// per call — none for a refusal, a skip under `?ifChanged=true`, or a `409`;
/// one for the export's outcome; one for a failure before the export on a mart
/// `system.tables` lists (the exact list is this module's "What is recorded"
/// section on `export`). The acceptance test counts on it. A failed write is
/// logged, never propagated — this table is a history view, not a correctness
/// dependency of the export itself (`gold_export_history::record_export_run`'s
/// doc comment).
///
/// `export_result` is the converted result, so the row's `error` is the
/// sentence the response carries (`DATA-49`, QA `LH-DATA-1-01`) — the
/// `ApiError`'s own text, never the `Display` of a `GoldExportError`, which
/// holds upstream text for the log. A failure that happens before the export
/// starts is recorded from the error alone ([`early_failure`], `DATA-56`,
/// #484 review R4).
#[allow(
    clippy::cast_possible_truncation,
    reason = "rows_exported is a usize from an in-memory Vec of one ClickHouse batch, \
              never near u64::MAX"
)]
async fn record_export_history(
    state: &AppState,
    mart: &str,
    zone: PublishZone,
    triggered_by: &str,
    started_at: time::OffsetDateTime,
    finished_at: time::OffsetDateTime,
    content_fingerprint: &str,
    export_result: Result<&gold_export::GoldExportResult, &ApiError>,
) {
    let error_message = stored_error(export_result);
    let history_row = gold_export_history::NewGoldExportRun {
        mart,
        status: if export_result.is_ok() {
            "success"
        } else {
            "failed"
        },
        rows_exported: export_result.ok().map(|r| r.rows_exported as u64),
        format_version: export_result.ok().map(|r| r.format_version),
        snapshot_id: export_result.ok().and_then(|r| r.snapshot_id),
        error: error_message.as_deref(),
        triggered_by,
        content_fingerprint,
        started_at_ms: started_at.unix_timestamp() * 1000,
        finished_at_ms: finished_at.unix_timestamp() * 1000,
    };
    if let Err(err) = gold_export_history::record_export_run_for_zone(
        &state.clickhouse,
        &history_row,
        zone.namespace_name(),
    )
    .await
    {
        tracing::error!(%err, mart, "failed to record gold export history");
    }
}

/// Who triggered the publish, for the history row: a service and a person are
/// told apart, and a call that authenticated only through the shared run token
/// names no person at all.
fn triggered_by(principal: Option<&Principal>) -> String {
    principal.map_or_else(
        || "unknown".to_owned(),
        |p| match p.id {
            PrincipalId::Service(_) => format!("service:{}", p.display_name),
            PrincipalId::User(_) => format!("user:{}", p.display_name),
        },
    )
}

/// A publish attempt that has passed the token check, the mart name and the
/// tenant gate — the facts a failure before the export still needs to leave a
/// run with (`DATA-56`, #484 review R4). It carries the gate's answer instead of
/// asking again, so a recording helper cannot be reached for a mart the caller
/// was never shown.
struct Attempt<'a> {
    state: &'a AppState,
    /// Whether `system.tables` lists the mart. The one answer that is never
    /// recorded with a failed run (see [`early_failure`]).
    exists: bool,
    /// DATA-65: the zone whose source schema was checked and whose
    /// history this attempt writes.
    zone: PublishZone,
    mart: &'a str,
    triggered_by: &'a str,
    /// When this attempt's row starts: the moment the mart was found to exist.
    started_at: time::OffsetDateTime,
}

impl<'a> Attempt<'a> {
    /// Opens the attempt on a mart the caller has already reached: asks whether
    /// `system.tables` lists it, which is the last step that answers without
    /// recording anything (`DATA-56` D19) — the engine that failed holds the
    /// history — and starts the clock its row would carry.
    ///
    /// # Errors
    ///
    /// Returns the classified `ClickHouse` failure of that read; nothing is
    /// recorded for it.
    async fn open(
        state: &'a AppState,
        mart: &'a str,
        triggered_by: &'a str,
        zone: PublishZone,
    ) -> Result<Self, ApiError> {
        let exists = mart_exists(
            &state.clickhouse,
            zone.source_ch_schema(&state.config.gold_source_schema),
            mart,
        )
        .await
        .map_err(|e| upstream_error::ch_error(&upstream_error::DATABASE, &e))?;
        Ok(Self {
            state,
            exists,
            zone,
            mart,
            triggered_by,
            started_at: time::OffsetDateTime::now_utc(),
        })
    }

    /// `?ifChanged=true`: the skip body when the mart is proven unchanged since
    /// its last successful export, `None` when it must be exported (unknown
    /// facts export, per [`if_changed_skip_reason`]). A read that fails is a
    /// failed publish, not a skip (`DATA-56`, #484 review R4).
    ///
    /// # Errors
    ///
    /// Returns the classified history-read failure, after [`early_failure`] has
    /// recorded it for a mart that exists.
    async fn skip_body(&self, fingerprint: Option<&str>) -> Result<Option<Value>, ApiError> {
        match unchanged_since_last_export_reason(self.state, self.mart, self.zone, fingerprint)
            .await
        {
            Ok(Some(reason)) => Ok(Some(skipped_body(&reason))),
            Ok(None) => Ok(None),
            Err(err) => Err(early_failure(self, fingerprint.unwrap_or(""), err).await),
        }
    }

    /// The catalog token the export publishes with. A token that cannot be read
    /// is a failed publish, recorded before the error is returned (`DATA-56`).
    ///
    /// # Errors
    ///
    /// Returns [`lakekeeper_token::token_unavailable_message`]'s fixed sentence
    /// as a `503`, after it is recorded for a mart that exists.
    async fn catalog_token(
        &self,
        fingerprint: Option<&str>,
    ) -> Result<lakehouse_core::secret::SecretValue, ApiError> {
        match read_catalog_token(&self.state.config.lakekeeper_gold_export_token_file).await {
            Ok(token) => Ok(token),
            Err(err) => Err(early_failure_under_lock(self, fingerprint.unwrap_or(""), err).await),
        }
    }
}

/// The mart's content fingerprint, or `None` for a name that is not a table
/// (`DATA-10` D2). A read that fails is a failed publish, recorded before the
/// error is returned (`DATA-56`).
///
/// # Errors
///
/// Returns the classified `ClickHouse` failure (`422`/`503` with a reference),
/// after [`early_failure`] has recorded it for a mart that exists.
async fn read_content_fingerprint(attempt: &Attempt<'_>) -> Result<Option<String>, ApiError> {
    if !attempt.exists {
        // DATA-56 D23: a name that is not a table goes on as it did before —
        // it is not refused here and no early failure is recorded for it.
        return Ok(None);
    }
    match gold_export_history::mart_content_fingerprint(
        &attempt.state.clickhouse,
        attempt
            .zone
            .source_ch_schema(&attempt.state.config.gold_source_schema),
        attempt.mart,
    )
    .await
    {
        Ok(fingerprint) => Ok(fingerprint),
        Err(e) => {
            let err = upstream_error::ch_error(&upstream_error::DATABASE, &e);
            Err(early_failure(attempt, "", err).await)
        }
    }
}

/// Records a publish that failed before `export_mart` was reached, and returns
/// the error the caller answers with (`DATA-56`, #484 review R4).
///
/// The rule (`DATA-56` D19): once the caller is authenticated and allowed and
/// the mart is shown to be theirs, a failure is a failed publish and leaves a
/// run — the fingerprint read, the `?ifChanged=true` history read, and the
/// catalog token are all inside that boundary. Before it, nothing is recorded:
/// the token check, the mart name, and the tenant gate all refuse the request
/// rather than fail it. `attempt.exists` is `false` for a name `system.tables`
/// does not list (D23): such a name goes on as before and no early failure is
/// recorded for it. A failed read of `system.tables` never gets here:
/// `Attempt::open` returns it unrecorded, so it never builds an `Attempt`
/// (review round 1, R5).
///
/// This is the PRE-LOCK helper, used for the content fingerprint and the
/// `?ifChanged=true` history read (review round 1, R3): the row is written only
/// when no publish of this mart is in flight. A publish in flight will write its
/// own row with an older `started_at`, which a fresher row here would hide — the
/// card would say "Last publish failed" although that publish succeeded, the
/// exact harm the `409` avoids by recording nothing. The lock is held across the
/// write, so the two cannot interleave. The catalog token is read with the lock
/// already held ([`early_failure_under_lock`]).
///
/// The write is best-effort, like every other history write here: when
/// `ClickHouse` is what failed, the row cannot be written and the card's own
/// read fails with it, so nothing can be said about "Last publish failed"
/// (`DATA-56` D21). The caller's error is returned unchanged either way.
async fn early_failure(
    attempt: &Attempt<'_>,
    content_fingerprint: &str,
    err: ApiError,
) -> ApiError {
    let lock_key = zone_lock_key(attempt.zone, attempt.mart);
    if let Ok(_guard) = attempt.state.gold_export_locks.try_acquire(&lock_key).await {
        record_early_failure(attempt, content_fingerprint, &err).await;
    }
    err
}

/// [`early_failure`] for the catalog token read, which `export` reaches with the
/// mart's lock already held: acquiring it again would always fail, so this
/// records without asking (review round 1, R3). A publish in flight cannot exist
/// here — this call IS the publish that holds the lock.
async fn early_failure_under_lock(
    attempt: &Attempt<'_>,
    content_fingerprint: &str,
    err: ApiError,
) -> ApiError {
    record_early_failure(attempt, content_fingerprint, &err).await;
    err
}

/// The one history write both early-failure helpers share: nothing for a name
/// `system.tables` does not list (D23), one failed row otherwise.
async fn record_early_failure(attempt: &Attempt<'_>, content_fingerprint: &str, err: &ApiError) {
    if attempt.exists {
        record_export_history(
            attempt.state,
            attempt.mart,
            attempt.zone,
            attempt.triggered_by,
            attempt.started_at,
            time::OffsetDateTime::now_utc(),
            content_fingerprint,
            Err(err),
        )
        .await;
    }
}

/// The sentence a failed publish stores, or `None` for a success.
///
/// Takes the converted result, not the `GoldExportError`, so this module cannot
/// store an upstream text by accident (`DATA-49`, QA `LH-DATA-1-01`): the
/// `ApiError` is what the response carries, and the row and the response are
/// meant to read the same. Borrowed, not owned, so a failure recorded before
/// the export starts can be stored and then answered (`DATA-56`).
fn stored_error(result: Result<&gold_export::GoldExportResult, &ApiError>) -> Option<String> {
    result.err().map(ToString::to_string)
}

/// Renders an `Iceberg` snapshot's Unix-millisecond commit time as an RFC
/// 3339 UTC string, or `None` if `ms` doesn't fall on a valid instant
/// (defensive only — every value this is ever called with comes from
/// `Snapshot::timestamp_ms`, which `iceberg-rust` derives from the
/// table's own committed metadata).
fn millis_to_rfc3339(ms: i64) -> Option<String> {
    time::OffsetDateTime::from_unix_timestamp(ms / 1000)
        .ok()
        .and_then(|dt| {
            dt.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
}

/// `GET /api/gold/export/{mart}` — read the Gold Iceberg table back
/// through `iceberg-rust` and report its row count, independent of
/// whatever the last `POST` claimed. This is the round-trip proof; it
/// does not touch `ClickHouse` at all.
///
/// A mart the catalog does not have answers `200` with `published: false`
/// and every other fact `null` ([`read_back_body`]) — never published is a
/// state, not an error (`DATA-49`, QA `LH-DATA-1-01`).
///
/// # Errors
///
/// Returns 401/503 from [`check_gold_read_token`] (`SEC-66`: the read-side
/// guard also accepts `gold:read`; this still reveals row counts, not
/// public data), 422 with the tenant gate's fixed sentence when the
/// deployment holds several tenants and names no catalog tenant
/// (`DATA-64`/`SEC-50`), 404 with the gate's own table sentence for a
/// signed-in person whose tenant does not own the shared catalog
/// (`DATA-64`/`SEC-50`), 503 with the shared catalog's own sentence when
/// the deployment cannot count its tenants (`SEC-50` R5), 503 if the
/// Lakekeeper token cannot be read, or 500 if the catalog refuses or fails
/// the call for any reason other than "table not found", or the Iceberg
/// read fails. The `DATA-64` tenant gate runs right after the mart name is
/// validated and BEFORE the Lakekeeper token file or Iceberg is touched,
/// so a caller whose reach does not cover the shared catalog learns
/// nothing about the mart.
pub async fn read_back(
    State(state): State<AppState>,
    Path(mart): Path<String>,
    headers: HeaderMap,
    Query(query): Query<ExportQuery>,
    principal: Option<Extension<Principal>>,
) -> ApiResult<ApiJson<Value>> {
    crate::routes::support::require_full_install(&state)?;

    let header_token = headers.get("x-run-token").and_then(|v| v.to_str().ok());
    check_gold_read_token(
        state.config.gold_export_run_token.as_deref(),
        header_token,
        query.token.as_deref(),
        principal.as_ref().map(|Extension(p)| p),
    )?;

    let zone = parse_zone(query.zone.as_deref())?;
    let mart_ident =
        Ident::new(&mart).map_err(|e| ApiError::BadRequest(format!("invalid mart: {e}")))?;

    // DATA-64 / SEC-50: read-back reads the SHARED catalog, so the gate
    // asks whose reach covers it — a signed-in person's own tenant, or the
    // catalog's own tenant for a job with no user (`export`'s own rule,
    // R4/D3). It runs BEFORE the Lakekeeper token file and the Iceberg read
    // below, so a caller whose reach does not cover the shared catalog is
    // refused with the gate's 404/422/503 and learns nothing about the mart.
    let actor = gold_export_gate_actor(principal.as_ref().map(|Extension(p)| p), &headers);
    let _ = gated_source_table(&state, mart_ident.as_str(), actor, zone).await?;

    let token = read_catalog_token(&state.config.lakekeeper_gold_export_token_file).await?;
    let iceberg_config = gold_export::iceberg_config(
        state.config.lakekeeper_catalog_uri.clone(),
        state.config.lakekeeper_warehouse.clone(),
        Some(token),
    );

    let readback =
        gold_export::read_back_row_count_for_zone(&iceberg_config, mart_ident.as_str(), zone)
            .await
            .map_err(ApiError::from)?;

    Ok(ApiJson(read_back_body_for_zone(
        mart_ident.as_str(),
        readback.as_ref(),
        zone,
    )))
}

/// A 64-bit Iceberg snapshot id as JSON.
///
/// Iceberg snapshot ids are signed 64-bit integers (routinely above
/// JavaScript's `Number.MAX_SAFE_INTEGER`, `2^53 - 1`). A JSON number would be
/// rounded silently by the browser's `JSON.parse`, so every Gold/Silver export
/// response carries the decimal string; an unmeasured id stays JSON `null`.
/// QA `LH-DATA-4-01` (`DATA-4`) and `LH-DATA-66-01`/`-03` (`DATA-66`).
fn snapshot_id_json(snapshot_id: Option<i64>) -> Value {
    snapshot_id.map_or(Value::Null, |id| Value::String(id.to_string()))
}

/// The body of `GET /api/gold/export/{mart}` and the assistant's
/// `get_gold_export` tool, in one place so the two cannot drift (`DATA-49`,
/// QA `LH-DATA-1-01`).
///
/// A mart never published answers `200` with `published: false` and every
/// other fact `null`, never an error and never an invented number: the
/// console treats "no export" as a normal state, and a 404 would make it a
/// failed request in the browser for something that is not an error.
#[allow(
    dead_code,
    reason = "the Gold-only read-back body is kept for pre-DATA-65 callers and pinned by tests; \
              production callers now go through read_back_body_for_zone"
)]
pub(crate) fn read_back_body(mart: &str, readback: Option<&gold_export::GoldReadBack>) -> Value {
    read_back_body_for_zone(mart, readback, PublishZone::Gold)
}

/// DATA-65: zone-aware read-back body. `zone` is added to the response;
/// every pre-existing field keeps its name and shape.
pub(crate) fn read_back_body_for_zone(
    mart: &str,
    readback: Option<&gold_export::GoldReadBack>,
    zone: PublishZone,
) -> Value {
    match readback {
        None => json!({
            "zone": zone.namespace_name(),
            "namespace": zone.namespace_name(),
            "table": mart,
            "published": false,
            "formatVersion": Value::Null,
            "rowsInIceberg": Value::Null,
            "snapshotId": Value::Null,
            "exportedAt": Value::Null,
        }),
        Some(readback) => json!({
            "zone": zone.namespace_name(),
            "namespace": zone.namespace_name(),
            "table": mart,
            "published": true,
            "formatVersion": readback.format_version,
            "rowsInIceberg": readback.rows,
            "snapshotId": snapshot_id_json(readback.snapshot_id),
            "exportedAt": readback.exported_at_ms.and_then(millis_to_rfc3339),
        }),
    }
}

/// Query parameters for `GET /api/gold/exports`.
#[derive(Debug, Deserialize)]
pub struct ExportsQuery {
    mart: String,
    /// Same shared-token/permission gate as `read_back` — see
    /// [`check_gold_read_token`].
    token: Option<String>,
    /// DATA-65: the publication zone whose runs are listed.
    zone: Option<String>,
}

/// `GET /api/gold/exports?mart=` — the most recent export attempts for one
/// mart, newest first, from `console.gold_export_run`
/// (`gold_export_history`). Same auth posture as `read_back`: it reveals
/// row counts and timing, not public data.
///
/// # Errors
///
/// Returns 400 if `mart` is missing/blank or not a valid identifier,
/// 401/503 from [`check_gold_read_token`] (`SEC-66`: the read-side guard
/// also accepts `gold:read`), 422 with the tenant gate's fixed sentence
/// when the deployment holds several tenants and names no catalog tenant
/// (`DATA-64`/`SEC-50`), 404 with the gate's own table sentence for a
/// signed-in person whose tenant does not own the shared catalog
/// (`DATA-64`/`SEC-50`), 503 with the shared catalog's own sentence when
/// the deployment cannot count its tenants (`SEC-50` R5), or 500 if the
/// `ClickHouse` query fails. The `DATA-64` tenant gate runs right after
/// the mart name is validated and BEFORE `ClickHouse` is touched, so
/// history the caller may not read is never queried.
pub async fn exports(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ExportsQuery>,
    principal: Option<Extension<Principal>>,
) -> ApiResult<ApiJson<Value>> {
    crate::routes::support::require_full_install(&state)?;

    let header_token = headers.get("x-run-token").and_then(|v| v.to_str().ok());
    check_gold_read_token(
        state.config.gold_export_run_token.as_deref(),
        header_token,
        query.token.as_deref(),
        principal.as_ref().map(|Extension(p)| p),
    )?;

    let zone = parse_zone(query.zone.as_deref())?;
    let mart_ident = Ident::new(query.mart.trim())
        .map_err(|e| ApiError::BadRequest(format!("invalid mart: {e}")))?;

    // DATA-64 / SEC-50: the history reveals the shared catalog mart's row
    // counts and timing, so it is gated exactly as `read_back` is — the
    // signed-in person as themselves, a job with no user as the catalog's
    // own tenant (R4, D3). The gate runs BEFORE `ClickHouse` is read, so a
    // caller whose reach does not cover the shared catalog gets the gate's
    // 404/422/503 and no history query is issued.
    let actor = gold_export_gate_actor(principal.as_ref().map(|Extension(p)| p), &headers);
    let _ = gated_source_table(&state, mart_ident.as_str(), actor, zone).await?;

    let runs = gold_export_history::list_export_runs_for_zone(
        &state.clickhouse,
        mart_ident.as_str(),
        50,
        zone.namespace_name(),
    )
    .await
    .map_err(|e| upstream_error::ch_error(&upstream_error::DATABASE, &e))?;

    Ok(ApiJson(json!({
        "mart": mart_ident.as_str(),
        "zone": zone.namespace_name(),
        "runs": runs,
    })))
}

/// `GET /api/gold/export/{mart}/consumers` — who read this mart's
/// published table, and how often (DATA-5, ADR 0016, plan D7).
///
/// The count is the API's own: every table load through the door
/// (`routes::iceberg_door`) is counted, and this route reads those
/// counts back. It answers:
///
/// - when outside reading is set up on this deployment:
///   `{ mart, supported: true, windowDays: 7, consumers: [{ identityId,
///   name, reads, lastReadAt }] }`, with the reads summed over the last
///   seven calendar days and the list ordered by reads descending;
/// - when it is not: `{ mart, supported: false, consumers: null, reason:
///   <the door's own reason> }` — the SAME sentence the door's own 503
///   carries, so the console says exactly what a tool would be told.
///   Never a count of zero: "not measured" and "measured, and nobody
///   read it" are different answers (principle 2).
///
/// The table is looked up under the name the EXPORT gave it in `zone`'s
/// namespace (`gold` or `silver`, via
/// `lakehouse_iceberg::gold::sanitize_mart_name`), so the count is found
/// under exactly that namespace and table name.
///
/// # Errors
///
/// Returns 400 if `mart` is not a valid identifier; 503 when this
/// deployment has no Postgres pool; 500 when the count cannot be read.
pub async fn consumers(
    State(state): State<AppState>,
    Path(mart): Path<String>,
    headers: HeaderMap,
    Query(query): Query<ExportQuery>,
    principal: Option<Extension<Principal>>,
) -> ApiResult<ApiJson<Value>> {
    crate::routes::support::require_full_install(&state)?;

    let zone = parse_zone(query.zone.as_deref())?;
    let mart_ident =
        Ident::new(&mart).map_err(|e| ApiError::BadRequest(format!("invalid mart: {e}")))?;
    let mart_name = mart_ident.as_str();

    // DATA-64 follow-up / SEC-50: this route reveals a mart's read
    // counts, so it is gated on the zone's source table exactly as the
    // export and read-back are — before the door or the engine is touched.
    let actor = gold_export_gate_actor(principal.as_ref().map(|Extension(p)| p), &headers);
    let _ = gated_source_table(&state, mart_name, actor, zone).await?;

    // The door's own readiness decides whether the count is measured at
    // all (D4, D7). Its refusal text is the door's own, so the console
    // and a tool are told the same thing.
    if let Err(problem) = crate::routes::iceberg_door::setup(&state).await {
        return Ok(ApiJson(json!({
            "mart": mart_name,
            "zone": zone.namespace_name(),
            "supported": false,
            "consumers": Value::Null,
            "reason": problem.reason(),
        })));
    }

    // The published table's name in `zone`'s namespace (`gold` or `silver`)
    // — the export names it this way (`gold::sanitize_mart_name`), so the
    // count is looked up under exactly that name.
    let table = lakehouse_iceberg::gold::sanitize_mart_name(mart_name)
        .map_err(|e| ApiError::BadRequest(format!("invalid mart: {e}")))?;

    let pool = pool(&state)?;
    // Seven calendar days, today included: the window the page shows.
    let since = time::OffsetDateTime::now_utc().date() - time::Duration::days(WINDOW_DAYS - 1);
    let consumers = lakehouse_store::outside_reads::outside_readers_of(
        pool,
        zone.namespace_name(),
        &table,
        since,
    )
    .await
    .map_err(ApiError::from)?;

    Ok(ApiJson(json!({
        "mart": mart_name,
        "zone": zone.namespace_name(),
        "supported": true,
        "windowDays": WINDOW_DAYS,
        "consumers": consumers,
    })))
}

/// How many days of reads the consumers route reports (DATA-5's spec:
/// "the page shows the last 7 days"; the history itself is kept for 90).
const WINDOW_DAYS: i64 = 7;

// ── Per-mart publication switches (DATA-1) ──────────────────────────────
//
// Whether `serving.{mart}` is being kept fresh in the `gold` Iceberg
// namespace is a per-mart setting (`gold_publication`, migration 0054)
// instead of the Build-menu button ADR 0010 shipped first: the scheduler
// reads the enabled set every night, an authored pipeline run re-exports
// its own mart, and switching a mart off only flips the flag — the
// Iceberg copy is never dropped by this feature (DATA-1 decision table).

/// Whether `{schema}.{mart}` exists in `system.tables` — the PUT route's
/// 404 gate. Same `system.tables` read `routes::catalog` builds its Gold
/// asset list from; the identifier is `Ident`-validated before it is
/// ever interpolated.
///
/// # Errors
///
/// Returns [`ChError`] if the query fails (a dead `ClickHouse` surfaces
/// as its classified [`ApiError`], never raw text).
// DATA-10 review SHOULD-FIX 1: delegating to gold_export_history::mart_exists
async fn mart_exists(ch: &ChClient, schema: &str, mart: &str) -> Result<bool, ChError> {
    gold_export_history::mart_exists(ch, schema, mart).await
}

/// Unix-millisecond `max(modification_time)` over the active parts of
/// `{schema}.{mart}`, or `None` when it has no active parts (a view, or
/// an engine without parts) — "not measured", never a guessed time.
///
/// DATA-10 review SHOULD-FIX 2: Measured, not assumed, on the compose
/// file's own `ClickHouse` 26.8 (plan §6): every INSERT creates a part
/// whose `modification_time` is the write time. This timestamp is still
/// queried for `lastChangedAt` in [`publication_body`] for console
/// display, but it is no longer used for any export or skip decision
/// (DATA-10 replaced timestamp-based skip with content fingerprinting).
/// The count guard is what makes a parts-less table `None` rather than
/// the epoch.
///
/// # Errors
///
/// Returns [`ChError`] if the query fails.
async fn mart_last_changed_at(
    ch: &ChClient,
    schema: &str,
    mart: &str,
) -> Result<Option<i64>, ChError> {
    let sql = format!(
        "SELECT toString(count()) AS parts, \
                toString(toUnixTimestamp(max(modification_time))) AS changed_s \
         FROM system.parts \
         WHERE database = {schema} AND table = {mart} AND active",
        schema = lakehouse_core::ident::SqlLiteral::from(schema),
        mart = lakehouse_core::ident::SqlLiteral::from(mart),
    );
    let rows = ch.rows(&sql, None).await?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let parts = row.get("parts").and_then(Value::as_str).unwrap_or("0");
    if parts == "0" {
        return Ok(None);
    }
    Ok(row
        .get("changed_s")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<i64>().ok())
        .map(|s| s * 1000))
}

/// The response body shared by the publication detail `GET` and `PUT`:
/// the stored switch plus the two measured freshness facts the console's
/// "Up to date"/"Out of date" line compares.
/// DATA-10 D4: Compare the current mart fingerprint with the last recorded
/// successful export's fingerprint.
///
/// Returns:
/// - `Some(false)` when both fingerprints are non-empty and identical (Up to date).
/// - `Some(true)` when both fingerprints are non-empty and differ (Out of date).
/// - `None` when either fingerprint is missing or empty (Not measured / Never published).
#[must_use]
pub fn compute_changed_since_export(
    current_fp: Option<&str>,
    last_fp: Option<&str>,
) -> Option<bool> {
    let current = current_fp?;
    let last = last_fp?;
    if current.is_empty() || last.is_empty() {
        return None;
    }
    Some(current != last)
}

/// The response body shared by the publication detail `GET` and `PUT`:
/// the stored switch plus the freshness facts the console compares.
///
/// `SEC-50` slice 2 T8 (M12): `changedSinceExport` is a READ of the mart —
/// the content fingerprint counts its rows — so the body asks the tenant
/// gate for the route's caller first, through the same helper the export
/// uses ([`gated_source_table`]), before its first `ClickHouse` read. A
/// caller whose reach does not cover the shared catalog gets the gate's
/// 404 and the mart is never read.
async fn publication_body(
    state: &AppState,
    mart: &str,
    zone: PublishZone,
    stored: Option<&GoldPublication>,
    can_edit: bool,
    actor: crate::routes::query::GateActor<'_>,
) -> Result<Value, ApiError> {
    // DATA-66 D4: a mart with no row answers `on_update` — the mode a
    // table gets when it is switched on — and an honest `null` for a
    // schedule it does not have.
    let enabled = stored.is_some_and(|row| row.enabled);
    let updated_at = stored.map(|row| row.updated_at.clone());
    let sync = PublicationSync::from_publication(stored);
    // DATA-66 D8: "the next time this schedule runs" is a fact of the
    // schedule, not of a run, so it is read here rather than stored.
    let now = time::OffsetDateTime::now_utc();
    // `SEC-50` slice 2 T8 (M12): the gate is the export's own, so the two
    // paths cannot drift. Its answer is the table name the export reads;
    // this body reads through the fingerprint helpers, which take the
    // schema and the mart, so only the refusal is used here.
    gated_source_table(state, mart, actor, zone).await?;
    let source_schema = zone.source_ch_schema(&state.config.gold_source_schema);
    let zone_name = zone.namespace_name();
    let last_changed_at = mart_last_changed_at(&state.clickhouse, source_schema, mart)
        .await
        .map_err(|e| upstream_error::ch_error(&upstream_error::DATABASE, &e))?;
    let last_export =
        gold_export_history::last_success_export_for_zone(&state.clickhouse, mart, zone_name)
            .await
            .map_err(|e| upstream_error::ch_error(&upstream_error::DATABASE, &e))?;
    // DATA-10 review SHOULD-FIX 1: mart_content_fingerprint moved to gold_export_history
    let current_fingerprint =
        gold_export_history::mart_content_fingerprint(&state.clickhouse, source_schema, mart)
            .await
            .map_err(|e| upstream_error::ch_error(&upstream_error::DATABASE, &e))?;
    let changed_since_export = compute_changed_since_export(
        current_fingerprint.as_deref(),
        last_export.as_ref().map(|e| e.content_fingerprint.as_str()),
    );
    let last_exported_at = last_export.as_ref().and_then(|e| e.started_at_ms);
    // `DATA-49` (QA `LH-DATA-1-01`): the newest run of any status, so the card
    // can say the last publish failed instead of reading "Up to date" through
    // five failed runs. A failed read here is classified like its neighbours.
    let newest_run =
        gold_export_history::last_export_run_for_zone(&state.clickhouse, mart, zone_name)
            .await
            .map_err(|e| upstream_error::ch_error(&upstream_error::DATABASE, &e))?;
    // PR #105 removed From<ChError>; classify, never surface ClickHouse text.
    let last_trim = gold_export_history::last_trim_for_zone(&state.clickhouse, mart, zone_name)
        .await
        .map_err(|e| upstream_error::ch_error(&upstream_error::DATABASE, &e))?;
    // DATA-6 D4: the latest-copy table's name, what it holds, and the
    // newest run's outcome — the same classified-ClickHouse-failure shape
    // as its neighbours (principle 4). `sanitize_mart_name` failing here
    // is a 400 `invalid mart`, the same mapping `consumers` uses.
    let sanitized_mart = lakehouse_iceberg::gold::sanitize_mart_name(mart)
        .map_err(|e| ApiError::BadRequest(format!("invalid mart: {e}")))?;
    let (latest_holds, latest_run) =
        crate::gold_latest_copy::latest_copy_state_for_zone(&state.clickhouse, mart, zone)
            .await
            .map_err(|e| upstream_error::ch_error(&upstream_error::DATABASE, &e))?;
    let mut body = json!({
        "mart": mart,
        "zone": zone_name,
        "enabled": enabled,
        "updatedAt": updated_at,
        "lastChangedAt": last_changed_at.and_then(millis_to_rfc3339),
        "lastExportedAt": last_exported_at.and_then(millis_to_rfc3339),
        "changedSinceExport": changed_since_export,
        "lastFailure": last_failure(newest_run.as_ref()),
        "canEdit": can_edit,
        "trim": last_trim,
        "latestCopy": {
            "table": format!(
                "{}.{}",
                zone_name,
                lakehouse_iceberg::gold::latest_table_name(&sanitized_mart)
            ),
            "holds": latest_holds,
            "lastRun": latest_run,
        },
    });
    if let Value::Object(map) = &mut body {
        map.extend(sync.json_fields(enabled, now));
    }
    Ok(body)
}

/// DATA-66: the sync part of [`publication_body`] and of the scheduler's
/// `GET /api/gold/publications` items, plus the `nextSyncAt` derived from
/// it (D5, D8). One helper for both, so a mode, a schedule and a time
/// zone cannot mean one thing on the card and another to the scheduler
/// (AGENTS.md rule 4).
struct PublicationSync {
    mode: SyncMode,
    schedule: Option<SyncSchedule>,
    time_zone: Option<String>,
}

impl PublicationSync {
    /// The setting a missing row answers (D4: `on_update`, no schedule).
    fn from_publication(publication: Option<&GoldPublication>) -> Self {
        publication.map_or_else(
            || Self {
                mode: SyncMode::OnUpdate,
                schedule: None,
                time_zone: None,
            },
            |row| Self {
                mode: row.sync_mode,
                schedule: row.schedule,
                time_zone: row.time_zone.clone(),
            },
        )
    }

    /// The `syncMode`/`schedule`/`timeZone`/`nextSyncAt` keys both
    /// responses carry. `schedule` and `timeZone` are `null` unless the
    /// mode is `scheduled`; `nextSyncAt` is `null` unless the mode is
    /// `scheduled` AND publishing is on (a switched-off row will not
    /// sync). A next time that cannot be worked out is `null`, never a
    /// guessed instant.
    fn json_fields(
        &self,
        enabled: bool,
        now: time::OffsetDateTime,
    ) -> serde_json::Map<String, Value> {
        let scheduled = self.mode == SyncMode::Scheduled;
        let mut fields = serde_json::Map::new();
        fields.insert("syncMode".to_owned(), json!(self.mode.as_str()));
        fields.insert(
            "schedule".to_owned(),
            json!(if scheduled { self.schedule } else { None }),
        );
        fields.insert(
            "timeZone".to_owned(),
            json!(if scheduled {
                self.time_zone.as_deref()
            } else {
                None
            }),
        );
        fields.insert(
            "nextSyncAt".to_owned(),
            json!(self.next_sync_at(enabled, now)),
        );
        fields
    }

    /// `next_run_after(zone, now)` as RFC 3339, or `None` (D8).
    fn next_sync_at(&self, enabled: bool, now: time::OffsetDateTime) -> Option<String> {
        let (true, SyncMode::Scheduled, Some(schedule), Some(time_zone)) =
            (enabled, self.mode, self.schedule, self.time_zone.as_deref())
        else {
            return None;
        };
        schedule
            .to_schedule()
            .next_run_after(time_zone, now)
            .ok()
            .and_then(|at| {
                at.format(&time::format_description::well_known::Rfc3339)
                    .ok()
            })
    }
}

/// DATA-66 D5/D10: read the `syncMode`/`schedule`/`timeZone` of a `PUT`
/// body into a [`SyncSetting`], with the fixed 400 sentences the feature
/// page promises. Absent `syncMode` means "leave the stored setting
/// alone" and is not parsed here.
fn parse_sync_setting(body: &PublicationBody, raw_mode: &str) -> Result<SyncSetting, ApiError> {
    let mode = SyncMode::parse(raw_mode).ok_or_else(|| {
        ApiError::BadRequest(
            "unknown sync mode: expected on_update, scheduled or manual".to_owned(),
        )
    })?;
    match mode {
        SyncMode::Scheduled => {
            let Some(schedule) = body.schedule.as_ref() else {
                return Err(ApiError::BadRequest(
                    "a scheduled sync needs a schedule and a time zone".to_owned(),
                ));
            };
            let part = |value: Option<i64>| {
                value
                    .and_then(|n| u8::try_from(n).ok())
                    .ok_or_else(|| ApiError::BadRequest("that schedule is not valid".to_owned()))
            };
            let schedule = match schedule.kind.as_str() {
                "hourly" => Schedule::Hourly {
                    minute: part(schedule.minute)?,
                },
                "daily" => Schedule::Daily {
                    hour: part(schedule.hour)?,
                    minute: part(schedule.minute)?,
                },
                _ => {
                    return Err(ApiError::BadRequest(
                        "schedule kind must be hourly or daily".to_owned(),
                    ));
                }
            };
            schedule
                .validate()
                .map_err(|_| ApiError::BadRequest("that schedule is not valid".to_owned()))?;
            let time_zone = body.time_zone.as_deref().ok_or_else(|| {
                ApiError::BadRequest("a scheduled sync needs a schedule and a time zone".to_owned())
            })?;
            if !zone_is_known(time_zone) {
                return Err(ApiError::BadRequest("unknown time zone".to_owned()));
            }
            Ok(SyncSetting {
                mode,
                schedule: Some(schedule),
                time_zone: Some(time_zone.to_owned()),
            })
        }
        SyncMode::OnUpdate | SyncMode::Manual => {
            if body.schedule.is_some() || body.time_zone.is_some() {
                return Err(ApiError::BadRequest(
                    "only a scheduled sync has a schedule and a time zone".to_owned(),
                ));
            }
            Ok(SyncSetting {
                mode,
                schedule: None,
                time_zone: None,
            })
        }
    }
}

/// The `lastFailure` field of [`publication_body`] (`DATA-49`, QA
/// `LH-DATA-1-01`): `null` unless the newest run of the mart is `failed`, then
/// the time it started and the sentence that was stored for it.
///
/// `lastExportedAt` and `changedSinceExport` keep describing the last
/// *successful* publish, so the card can show both facts at once. A row with no
/// stored reason says so instead of inventing one.
fn last_failure(newest: Option<&gold_export_history::LastExportRun>) -> Value {
    let Some(run) = newest.filter(|run| run.status == "failed") else {
        return Value::Null;
    };
    json!({
        "failedAt": run.started_at_ms.and_then(millis_to_rfc3339),
        "reason": run
            .error
            .clone()
            .unwrap_or_else(|| "The publish failed. No reason was recorded.".to_owned()),
    })
}

/// Borrow the Postgres pool, or fail with a 503. Mirrors
/// `routes::identity::pool`/`routes::pipelines::pool`: an UNCONFIGURED
/// Postgres is `Unavailable`, not `Internal` — the deployment is missing
/// `DATABASE_URL`, which is a "this route cannot work here" state, the
/// repo's documented 503 (PR slice B review S1).
fn pool(state: &AppState) -> Result<&sqlx::PgPool, ApiError> {
    state.pg.as_deref().ok_or_else(|| {
        ApiError::Unavailable(
            "gold publications unavailable: no Postgres pool is configured \
             (DATABASE_URL is missing or not a valid Postgres connection string)"
                .to_owned(),
        )
    })
}

/// `GET /api/gold/publications` — the enabled marts, and nothing else.
/// This is the scheduler's source of truth (DATA-1 task 5): a fresh
/// deployment publishes exactly this list, which is empty until a
/// `gold:export` principal switches a mart on.
///
/// The floor is the SEC-66 read grant (`gold:read`, or the wider
/// `gold:export`) in `POLICY_TABLE` PLUS [`check_gold_read_token`] in the
/// handler, same two-layer shape as the other Gold GETs: the scheduler
/// authenticates with its run token or service identity; a human session
/// needs one of the two Gold grants. A publication list is not secret the
/// way row data is, but it does reveal what a deployment considers its
/// "open format" copy — same posture as `GET /api/gold/exports`.
///
/// # Errors
///
/// Returns 401/503 from [`check_gold_read_token`], 503 when Postgres is not
/// configured ([`pool`]; this feature is Postgres-backed, unlike the
/// export routes), or 500 for a store failure (classified, never raw
/// upstream text).
pub async fn publications(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ExportQuery>,
    principal: Option<Extension<Principal>>,
) -> ApiResult<ApiJson<Value>> {
    crate::routes::support::require_full_install(&state)?;

    let header_token = headers.get("x-run-token").and_then(|v| v.to_str().ok());
    check_gold_read_token(
        state.config.gold_export_run_token.as_deref(),
        header_token,
        query.token.as_deref(),
        principal.as_ref().map(|Extension(p)| p),
    )?;

    let pool = pool(&state)?;
    let enabled = lakehouse_store::gold_publication::list_enabled(pool)
        .await
        .map_err(ApiError::from)?;
    // DATA-66: each item carries how that publication syncs, so the
    // scheduler can log it and the console's all-marts page can show it
    // from one read. `nextSyncAt` is measured here, never stored.
    let now = time::OffsetDateTime::now_utc();
    let publications: Vec<Value> = enabled
        .iter()
        .map(|p| {
            let mut item = json!({
                "zone": p.zone,
                "mart": p.mart,
                "enabled": p.enabled,
                "updatedAt": p.updated_at
            });
            if let Value::Object(map) = &mut item {
                map.extend(PublicationSync::from_publication(Some(p)).json_fields(p.enabled, now));
            }
            item
        })
        .collect();
    Ok(ApiJson(json!({ "publications": publications })))
}

/// `GET /api/gold/sync-due` — the watcher's door (`DATA-66` D8): which
/// enabled publications should sync now, each with the deterministic
/// `runKey` Dagster's `iceberg_sync_sensor` turns into one `RunRequest`.
///
/// The rules live in [`crate::iceberg_sync::due_syncs`], not here: this
/// handler only reads the enabled rows (Postgres), one `system.parts`
/// change signal and one newest-run read (`ClickHouse`), and passes them
/// on. The part read is the cheap M4 signal; the run the sensor starts
/// still sends `ifChanged=true`, so the content fingerprint makes the
/// exact decision.
///
/// The floor is the SEC-66 read grant (`gold:read`, or the wider
/// `gold:export`) in `POLICY_TABLE` PLUS [`check_export_token`] in the
/// handler (`DATA-66` D10): the same two-layer shape as `publications`,
/// through the same shared-token and service-identity paths the
/// scheduler uses.
///
/// # Errors
///
/// Returns 401/503 from [`check_export_token`], 503 when Postgres is not
/// configured ([`pool`]), or a classified store/`ClickHouse` failure
/// (`SEC-11`: never the upstream text).
pub async fn sync_due(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ExportQuery>,
    principal: Option<Extension<Principal>>,
) -> ApiResult<ApiJson<Value>> {
    crate::routes::support::require_full_install(&state)?;

    let header_token = headers.get("x-run-token").and_then(|v| v.to_str().ok());
    check_export_token(
        state.config.gold_export_run_token.as_deref(),
        header_token,
        query.token.as_deref(),
        principal.as_ref().map(|Extension(p)| p),
    )?;

    let pool = pool(&state)?;
    let enabled = lakehouse_store::gold_publication::list_enabled(pool)
        .await
        .map_err(ApiError::from)?;
    let publications: Vec<crate::iceberg_sync::DuePublication> = enabled
        .iter()
        .map(crate::iceberg_sync::DuePublication::from_publication)
        .collect();
    let now = time::OffsetDateTime::now_utc();
    let changes = crate::iceberg_sync::active_part_changes(
        &state.clickhouse,
        &state.config.gold_source_schema,
    )
    .await
    .map_err(|e| upstream_error::ch_error(&upstream_error::DATABASE, &e))?;
    let newest_runs = crate::iceberg_sync::newest_runs(&state.clickhouse)
        .await
        .map_err(|e| upstream_error::ch_error(&upstream_error::DATABASE, &e))?;
    let due = crate::iceberg_sync::due_syncs(now, &publications, &changes, &newest_runs);
    Ok(ApiJson(json!({ "due": due })))
}

/// `GET /api/gold/export/{mart}/publication` — one mart's publication
/// state: the stored switch, the two measured freshness facts, and
/// `lastFailure` when the mart's newest run failed (`DATA-49`, QA
/// `LH-DATA-1-01`).
///
/// A mart with no `gold_publication` row is OFF (the default), reported
/// as `enabled: false, updatedAt: null` — a missing row is a state, not
/// an error. `lastChangedAt`/`lastExportedAt` are honest `null`s when
/// they cannot be measured (no active parts; no successful export yet) —
/// the console renders "Not measured"/"Never published" from exactly
/// these nulls, never a guessed time.
///
/// # Errors
///
/// Returns 400 for a mart that is not a valid identifier, 503 when
/// Postgres is not configured ([`pool`]), 404 with the tenant gate's own
/// table sentence for a caller whose reach does not cover the shared
/// catalog (`SEC-50` slice 2 T8), or classified store/`ClickHouse` errors
/// otherwise.
pub async fn publication(
    State(state): State<AppState>,
    Path(mart): Path<String>,
    headers: HeaderMap,
    Query(query): Query<ExportQuery>,
    principal: Option<Extension<Principal>>,
) -> ApiResult<ApiJson<Value>> {
    crate::routes::support::require_full_install(&state)?;

    let zone = parse_zone(query.zone.as_deref())?;
    let mart_ident =
        Ident::new(&mart).map_err(|e| ApiError::BadRequest(format!("invalid mart: {e}")))?;
    let pool = pool(&state)?;
    let stored = lakehouse_store::gold_publication::get_in_zone(
        pool,
        zone.namespace_name(),
        mart_ident.as_str(),
    )
    .await
    .map_err(ApiError::from)?;
    let can_edit = principal
        .as_ref()
        .is_some_and(|Extension(p)| p.has("gold:export"));
    // `SEC-50` slice 2 T8 (M12/`SEC-50` R4): the body reads the mart, so it
    // is gated as the route's caller — a person as themselves (`X-Tenant`
    // honoured), a job with no user as the catalog's tenant.
    let actor = gold_export_gate_actor(principal.as_ref().map(|Extension(p)| p), &headers);
    let body = publication_body(
        &state,
        mart_ident.as_str(),
        zone,
        stored.as_ref(),
        can_edit,
        actor,
    )
    .await?;
    Ok(ApiJson(body))
}

/// Body of `PUT /api/gold/export/{mart}/publication`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicationBody {
    /// Whether the scheduler should keep this mart's Iceberg copy fresh.
    /// `false` only flips the flag — the existing Iceberg table is never
    /// dropped by this feature (DATA-1 decision table).
    enabled: bool,
    /// DATA-66 D2: `on_update`, `scheduled` or `manual`. Absent means
    /// "leave the stored setting alone", so a pre-DATA-66 console that
    /// sends only `enabled` cannot reset a schedule.
    sync_mode: Option<String>,
    /// DATA-66 D5: the slot, required when `syncMode` is `scheduled`.
    schedule: Option<ScheduleBody>,
    /// DATA-66 D5: the IANA zone the slot is read in, required when
    /// `syncMode` is `scheduled`.
    time_zone: Option<String>,
}

/// The `schedule` object of a `PUT` body (DATA-66 D5):
/// `{"kind":"hourly","minute":15}` or
/// `{"kind":"daily","hour":4,"minute":0}`. Kept loose (strings and
/// `i64`s) so an unknown kind or an out-of-range value is this module's
/// fixed 400 sentence, not a serde 422.
#[derive(Debug, Deserialize)]
pub struct ScheduleBody {
    kind: String,
    #[serde(default)]
    hour: Option<i64>,
    #[serde(default)]
    minute: Option<i64>,
}

/// Best-effort audit row for a successful toggle, following
/// `routes::pipelines::record_pipeline_audit`'s posture: a failed audit
/// write is logged, never propagated — it must not turn an already-
/// succeeded configuration change into a 500.
async fn record_publication_audit(
    state: &AppState,
    principal: &Principal,
    mart: &str,
    publication: &GoldPublication,
) {
    let event = NewAuditEvent {
        principal_id: Some(principal.id.uuid().to_string()),
        principal_kind: Some(principal.kind_for_audit().to_owned()),
        actor_label: Some(principal.display_name.clone()),
        action: "gold.publication_set".to_owned(),
        resource_kind: Some("gold_mart".to_owned()),
        resource_id: Some(mart.to_owned()),
        // DATA-66: the audit row records the mode and the schedule the
        // PUT left behind, so a schedule change is as visible as an
        // on/off flip (the read responses' shape, camelCase).
        args: Some(json!({
            "enabled": publication.enabled,
            "syncMode": publication.sync_mode.as_str(),
            "schedule": publication.schedule,
            "timeZone": &publication.time_zone,
        })),
        outcome: "executed".to_owned(),
        detail: None,
        run_id: None,
        approval_id: None,
        session_id: None,
    };
    audit_coverage::record_best_effort(state, event).await;
}

/// `PUT /api/gold/export/{mart}/publication` — switch one mart's
/// publishing on or off, and (DATA-66) choose how closely it follows
/// `ClickHouse`. `POLICY_TABLE` floors this route at
/// `RequiresPermission("gold:export")`, so the handler never re-checks
/// the permission (fail closed at the gate); it needs the principal only
/// to record who flipped the switch.
///
/// DATA-66 D2/D4: `syncMode` is optional. Absent, the stored mode and
/// schedule are left alone, so an old console's `{enabled: true}` can
/// never reset a schedule. Present, it replaces the whole setting:
/// `scheduled` needs a `schedule` and a known `timeZone`, and
/// `on_update`/`manual` must send neither. The audit row records the
/// mode and the schedule the write left behind.
///
/// Returns 404 when `serving.{mart}` does not exist — measured against
/// `system.tables`, not assumed — so a typo cannot silently enable
/// publishing for a mart nobody can build.
///
/// # Errors
///
/// Returns 400 for a mart that is not a valid identifier, 404 for an
/// unknown mart, 503 when Postgres is not configured ([`pool`]), 401 if
/// the gate somehow let a principal-less request through (never, through
/// the router), or classified store/`ClickHouse` errors otherwise.
pub async fn set_publication(
    State(state): State<AppState>,
    Path(mart): Path<String>,
    headers: HeaderMap,
    Query(query): Query<ExportQuery>,
    principal: Option<Extension<Principal>>,
    // The body extractor is deliberately LAST: axum requires consuming
    // extractors at the end of the argument list (every sibling handler
    // here follows the same order).
    Json(body): Json<PublicationBody>,
) -> ApiResult<ApiJson<Value>> {
    crate::routes::support::require_full_install(&state)?;

    let zone = parse_zone(query.zone.as_deref())?;
    let Some(Extension(principal)) = principal else {
        return Err(ApiError::unauthorized().into());
    };
    let mart_ident =
        Ident::new(&mart).map_err(|e| ApiError::BadRequest(format!("invalid mart: {e}")))?;
    let pool = pool(&state)?;
    let exists = mart_exists(
        &state.clickhouse,
        zone.source_ch_schema(&state.config.gold_source_schema),
        mart_ident.as_str(),
    )
    .await
    .map_err(|e| upstream_error::ch_error(&upstream_error::DATABASE, &e))?;
    if !exists {
        return Err(ApiError::NotFound(format!(
            "mart {:?} does not exist in {}",
            mart_ident.as_str(),
            state.config.gold_source_schema
        ))
        .into());
    }

    // DATA-66 review R1: the whole body is validated BEFORE the first
    // write. The upsert used to run first, so a PUT refused on its sync
    // body (`scheduled` with no time zone) answered 400 after `enabled`
    // was already stored — a refused request that half-succeeded. Parsing
    // here means every 400 below leaves the stored row exactly as it was.
    //
    // DATA-66: a body WITHOUT `syncMode` leaves the stored setting alone
    // (an old console sends only `enabled`); a body WITH it replaces the
    // mode and the schedule together, so a mode can never be left with a
    // schedule that belongs to another one.
    let setting = body
        .sync_mode
        .as_deref()
        .map(|raw_mode| parse_sync_setting(&body, raw_mode))
        .transpose()?;
    let mut updated = lakehouse_store::gold_publication::upsert_in_zone(
        pool,
        zone.namespace_name(),
        mart_ident.as_str(),
        body.enabled,
        principal.id.uuid(),
    )
    .await
    .map_err(ApiError::from)?;
    if let Some(setting) = setting {
        let Some(with_sync) = lakehouse_store::gold_publication::set_sync_in_zone(
            pool,
            zone.namespace_name(),
            mart_ident.as_str(),
            &setting,
            principal.id.uuid(),
        )
        .await
        .map_err(ApiError::from)?
        else {
            // The upsert above wrote the row, so this is unreachable; a
            // 404 keeps the route honest rather than pretending a setting
            // was stored somewhere.
            return Err(ApiError::NotFound(format!(
                "mart {:?} does not exist in {}",
                mart_ident.as_str(),
                zone.source_ch_schema(&state.config.gold_source_schema)
            ))
            .into());
        };
        updated = with_sync;
    }
    record_publication_audit(&state, &principal, mart_ident.as_str(), &updated).await;

    let body = publication_body(
        &state,
        mart_ident.as_str(),
        zone,
        Some(&updated),
        true,
        // `SEC-50` slice 2 T8: the response body reads the mart, so it is
        // gated as the person who flipped the switch (the handler holds
        // their principal; `SEC-50` R4).
        gold_export_gate_actor(Some(&principal), &headers),
    )
    .await?;
    Ok(ApiJson(body))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::collections::HashMap;

    use axum::http::{Request, StatusCode};
    use lakehouse_auth::PermissionSet;
    use tower::ServiceExt;

    use super::*;
    use crate::config::Config;

    /// Same idiom `routes::connectors::tests::state_without_pool` uses: a
    /// deliberately-malformed `DATABASE_URL` so `AppState::new` boots with
    /// no live Postgres pool, proving a route is reachable (mounted +
    /// policy-gated) without needing a real database.
    fn state_without_pool() -> AppState {
        let mut env = HashMap::new();
        env.insert("DATABASE_URL".to_owned(), "not a postgres url".to_owned());
        AppState::new(Config::from_map(&env).unwrap())
    }

    /// The consumers route is registered and policy-gated: with no
    /// credential the auth gate answers before the handler body, so this
    /// proves routing + policy wiring (never a 404, which would mean the
    /// route was not registered). What it answers for an AUTHENTICATED
    /// caller needs a Postgres pool, so it is proven in
    /// `tests/iceberg_door.rs` instead.
    #[tokio::test]
    async fn the_gold_consumers_route_is_registered_and_gated() {
        let app = crate::routes::router(state_without_pool());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/gold/export/sales/consumers")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // No principal/token presented -> the router's auth_gate for
        // RequiresAuth still runs before the handler body, so this proves
        // routing + policy wiring (never 404), matching every other
        // "route is registered" test in this crate's style (see
        // routes::connectors::tests, the other "route is registered" tests).
        assert_ne!(response.status(), StatusCode::NOT_FOUND);
    }

    fn service_principal() -> Principal {
        Principal {
            id: PrincipalId::Service(uuid::Uuid::new_v4()),
            tenant_ids: vec![],
            display_name: "gold-export-scheduler".to_owned(),
            permissions: PermissionSet::parse("gold:export"),
            provider: "service".to_owned(),
            must_change_password: false,
            role_names: Vec::new(),
        }
    }

    fn human_principal_with(permissions: &str) -> Principal {
        Principal {
            id: PrincipalId::User(uuid::Uuid::new_v4()),
            tenant_ids: vec![],
            display_name: "operator".to_owned(),
            permissions: PermissionSet::parse(permissions),
            provider: "session".to_owned(),
            must_change_password: false,
            role_names: Vec::new(),
        }
    }

    #[test]
    fn gold_export_permission_passes_even_with_no_token_configured() {
        assert!(
            check_export_token(None, None, None, Some(&human_principal_with("gold:export")))
                .is_ok()
        );
    }

    #[test]
    fn gold_export_permission_passes_even_when_a_token_is_configured_and_not_presented() {
        // D4 (CHANGELOG.md) forbids FAIL-OPEN — letting an unauthenticated
        // or under-permissioned caller through when a token is unset. It
        // does not require that a token, once configured, become the
        // ONLY accepted credential: a principal explicitly granted
        // gold:export (e.g. via a console session) is exactly the kind
        // of caller D4's floor already exists to distinguish from "any
        // signed-up user" — see check_export_token's doc comment. Without
        // this, a deployment that sets GOLD_EXPORT_RUN_TOKEN (for the
        // Dagster schedule) would make the console's "Export now" button
        // permanently unusable for every human operator.
        assert!(
            check_export_token(
                Some("secret"),
                None,
                None,
                Some(&human_principal_with("gold:export")),
            )
            .is_ok()
        );
    }

    /// `SEC-66`: a person holding the read grant can open the Gold GETs
    /// whether or not a run token is configured, without presenting one —
    /// the policy gate admits them and this handler guard must not undo it.
    #[test]
    fn gold_read_permission_passes_the_read_guard_with_or_without_a_configured_token() {
        assert!(
            check_gold_read_token(None, None, None, Some(&human_principal_with("gold:read")))
                .is_ok()
        );
        assert!(
            check_gold_read_token(
                Some("secret"),
                None,
                None,
                Some(&human_principal_with("gold:read")),
            )
            .is_ok()
        );
    }

    /// `SEC-66`: the read grant stays read-only — the export WRITE still
    /// calls `check_export_token` directly and must refuse it.
    #[test]
    fn gold_read_permission_does_not_pass_the_write_guard() {
        assert!(
            check_export_token(None, None, None, Some(&human_principal_with("gold:read"))).is_err()
        );
        assert!(
            check_export_token(
                Some("secret"),
                None,
                None,
                Some(&human_principal_with("gold:read")),
            )
            .is_err()
        );
    }

    /// `SEC-66`: the scheduler's two token paths are unchanged by the new
    /// read guard — the shared token and an unscoped service principal
    /// still pass exactly as they did through `check_export_token`.
    #[test]
    fn read_guard_still_accepts_the_shared_token_and_an_unscoped_service_principal() {
        assert!(check_gold_read_token(Some("secret"), Some("secret"), None, None).is_ok());
        let mut service = service_principal();
        service.permissions = PermissionSet::parse("");
        assert!(check_gold_read_token(None, None, None, Some(&service)).is_ok());
    }

    #[test]
    fn no_configured_token_still_accepts_a_service_principal_with_no_explicit_scope() {
        // Unchanged behavior from before this task: a service principal
        // was always sufficient, regardless of its own permission set.
        let mut service = service_principal();
        service.permissions = PermissionSet::parse("");
        assert!(check_export_token(None, None, None, Some(&service)).is_ok());
    }

    #[test]
    fn no_configured_token_rejects_a_human_principal_without_the_permission() {
        let err = check_export_token(
            None,
            None,
            None,
            Some(&human_principal_with("catalog:read")),
        )
        .unwrap_err();
        assert!(matches!(err, ApiError::Unavailable(_)));
    }

    #[test]
    fn no_configured_token_rejects_no_principal_at_all() {
        assert!(check_export_token(None, None, None, None).is_err());
    }

    #[test]
    fn configured_token_rejects_an_unpermissioned_session_presenting_the_wrong_token() {
        // The token path's refusal is unchanged for anyone NOT holding
        // gold:export: a wrong/missing token still 401s exactly as
        // before this task.
        let err = check_export_token(
            Some("secret"),
            None,
            Some("wrong"),
            Some(&human_principal_with("catalog:read")),
        )
        .unwrap_err();
        assert!(
            matches!(err, ApiError::Unauthorized(_)) || err.to_string().contains("unauthorized")
        );
    }

    #[test]
    fn configured_token_forbids_a_signed_in_user_without_the_permission_who_sent_no_token() {
        // QA LH-DATA-1-02 (plan D6): 403 so the console does not read it as
        // an expired session.
        let err = check_export_token(
            Some("secret"),
            None,
            None,
            Some(&human_principal_with("catalog:read")),
        )
        .unwrap_err();
        assert!(matches!(err, ApiError::PermissionDenied(_)));
        assert_eq!(err.status(), 403);
    }

    #[test]
    fn configured_token_still_401s_a_user_without_the_permission_who_sent_a_wrong_token() {
        let err = check_export_token(
            Some("secret"),
            Some("wrong"),
            None,
            Some(&human_principal_with("catalog:read")),
        )
        .unwrap_err();
        assert_eq!(err.status(), 401);
    }

    #[test]
    fn configured_token_still_401s_when_there_is_no_principal_and_no_token() {
        let err = check_export_token(Some("secret"), None, None, None).unwrap_err();
        assert_eq!(err.status(), 401);
    }

    // ── compute_changed_since_export (DATA-10 T3 / D4) ──────────────────

    #[test]
    fn compute_changed_since_export_reports_false_on_match() {
        let changed = compute_changed_since_export(Some("10:111:222"), Some("10:111:222"));
        assert_eq!(changed, Some(false));
    }

    #[test]
    fn compute_changed_since_export_reports_true_on_difference() {
        let changed = compute_changed_since_export(Some("10:111:222"), Some("10:333:222"));
        assert_eq!(changed, Some(true));
    }

    #[test]
    fn compute_changed_since_export_reports_none_when_unmeasured() {
        assert_eq!(compute_changed_since_export(None, Some("10:111:222")), None);
        assert_eq!(compute_changed_since_export(Some("10:111:222"), None), None);
        assert_eq!(
            compute_changed_since_export(Some(""), Some("10:111:222")),
            None
        );
        assert_eq!(
            compute_changed_since_export(Some("10:111:222"), Some("")),
            None
        );
        assert_eq!(compute_changed_since_export(None, None), None);
    }

    // ── if_changed_skip_reason (DATA-10 T2 / DATA-1 task 4) ─────────────

    #[test]
    fn unchanged_mart_matching_fingerprint_is_skipped_with_a_reason() {
        let skip = if_changed_skip_reason(
            Some("10:11129132029957349367:16812361877011020269"),
            Some("10:11129132029957349367:16812361877011020269"),
            Some(1_700_000_000_000),
            false,
        )
        .expect("matching fingerprint must skip");
        assert!(skip.starts_with("unchanged since "), "{skip}");
    }

    #[test]
    fn differing_fingerprints_export_fail_toward_publishing() {
        assert!(
            if_changed_skip_reason(
                Some("10:111:222"),
                Some("10:333:222"),
                Some(1_700_000_000_000),
                false,
            )
            .is_none()
        );
    }

    #[test]
    fn no_success_row_exports() {
        assert!(if_changed_skip_reason(Some("10:111:222"), None, None, false).is_none());
    }

    #[test]
    fn empty_stored_fingerprint_exports() {
        assert!(
            if_changed_skip_reason(Some("10:111:222"), Some(""), Some(1_700_000_000_000), false,)
                .is_none()
        );
    }

    #[test]
    fn empty_or_missing_current_fingerprint_exports() {
        assert!(
            if_changed_skip_reason(Some(""), Some("10:111:222"), Some(1_700_000_000_000), false,)
                .is_none()
        );
        assert!(
            if_changed_skip_reason(None, Some("10:111:222"), Some(1_700_000_000_000), false)
                .is_none()
        );
        assert!(if_changed_skip_reason(None, None, None, false).is_none());
    }

    /// QA `LH-DATA-1-01` (`DATA-49`): a failed newest run publishes even when
    /// the fingerprint matches the last success — otherwise every scheduled run
    /// would be skipped and the card would stay "Last publish failed".
    #[test]
    fn a_failed_newest_run_is_never_skipped_even_when_the_fingerprint_matches() {
        assert!(
            if_changed_skip_reason(
                Some("10:111:222"),
                Some("10:111:222"),
                Some(1_700_000_000_000),
                true,
            )
            .is_none(),
            "a failed newest run is a doubt, and doubt fails toward publishing"
        );
    }

    /// The `lastFailure` field is null unless the newest run failed, whatever the
    /// last successful publish says.
    #[test]
    fn last_failure_is_null_when_the_newest_run_succeeded_or_there_is_none() {
        assert_eq!(last_failure(None), Value::Null);
        assert_eq!(
            last_failure(Some(&gold_export_history::LastExportRun {
                status: "success".to_owned(),
                started_at_ms: Some(1_700_000_000_000),
                error: None,
            })),
            Value::Null
        );
    }

    /// A failed newest run carries the time it started and the stored sentence.
    #[test]
    fn last_failure_carries_the_time_and_the_stored_sentence_when_the_newest_run_failed() {
        let failure = last_failure(Some(&gold_export_history::LastExportRun {
            status: "failed".to_owned(),
            started_at_ms: Some(1_700_000_000_000),
            error: Some("The catalog request failed. Reference: abc".to_owned()),
        }));
        assert_eq!(
            failure["reason"],
            "The catalog request failed. Reference: abc"
        );
        assert_eq!(failure["failedAt"], "2023-11-14T22:13:20Z");
    }

    // ── The read-back body (DATA-49, QA LH-DATA-1-01) ─────────────────────

    /// A mart the catalog does not have is "not published": every other fact is
    /// null, so the card invents neither a row count nor a time.
    #[test]
    fn the_read_back_of_a_mart_never_published_says_so_and_invents_no_number() {
        let body = read_back_body("never_published", None);
        assert_eq!(body["published"], Value::Bool(false));
        assert_eq!(body["table"], "never_published");
        assert_eq!(body["namespace"], lakehouse_iceberg::gold::GOLD_NAMESPACE);
        for field in ["formatVersion", "rowsInIceberg", "snapshotId", "exportedAt"] {
            assert!(body[field].is_null(), "{field} must be null: {body}");
        }
    }

    /// A published mart keeps today's fields and says it is published.
    #[test]
    fn the_read_back_of_a_published_mart_keeps_its_fields_and_says_published() {
        let readback = gold_export::GoldReadBack {
            format_version: 2,
            rows: 5,
            snapshot_id: Some(42),
            exported_at_ms: Some(1_700_000_000_000),
        };
        let body = read_back_body("orders_rollup", Some(&readback));
        assert_eq!(body["published"], Value::Bool(true));
        assert_eq!(body["formatVersion"], 2);
        assert_eq!(body["rowsInIceberg"], 5);
        assert_eq!(body["snapshotId"], "42");
        assert_eq!(body["exportedAt"], "2023-11-14T22:13:20Z");
    }

    /// QA `LH-DATA-4-01` (`DATA-4`) / `LH-DATA-66-01`/`-03` (`DATA-66`):
    /// Iceberg snapshot ids are signed 64-bit and routinely exceed JavaScript's
    /// `Number.MAX_SAFE_INTEGER`; every export and read-back response must emit
    /// them as exact decimal strings, never JSON numbers the browser would round.
    #[test]
    fn snapshot_ids_above_javascript_safe_integer_serialize_as_exact_strings() {
        let snapshot_id = 8_219_238_021_878_905_502_i64;
        assert_eq!(
            snapshot_id_json(Some(snapshot_id)),
            json!("8219238021878905502")
        );
        assert_eq!(snapshot_id_json(None), Value::Null);

        let readback = gold_export::GoldReadBack {
            format_version: 2,
            rows: 5,
            snapshot_id: Some(snapshot_id),
            exported_at_ms: Some(1_700_000_000_000),
        };
        let body = read_back_body("orders_rollup", Some(&readback));
        assert_eq!(body["snapshotId"], json!("8219238021878905502"));
        assert!(body["snapshotId"].is_string(), "{body}");
    }

    // ── The stored and answered sentence (DATA-49, QA LH-DATA-1-01) ──────

    /// QA `LH-DATA-1-01` (`DATA-49`): the batch text can hold a cell value and
    /// the Arrow or Iceberg library's words. It is classified — fixed sentence,
    /// reference id — before it reaches a response or a stored row, and the
    /// status stays `422` as it was.
    #[test]
    fn a_batch_failure_answers_a_fixed_sentence_with_a_reference_and_never_the_value() {
        let err = ApiError::from(GoldExportError::Batch(
            "amount: \"12,5\" is not a valid decimal".to_owned(),
        ));
        assert_eq!(err.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let text = err.to_string();
        assert!(
            text.starts_with(
                "A value in this table could not be written in open format. Reference: "
            ),
            "{text}"
        );
        assert!(
            !text.contains("12,5"),
            "the cell value must not travel: {text}"
        );
    }

    /// QA `LH-DATA-1-01` (`DATA-49`): the history row stores the sentence the
    /// response carried, so the card's reason and the answer read the same and
    /// neither holds the engine's own text or its version.
    #[test]
    fn the_stored_error_of_a_failed_publish_is_the_classified_sentence() {
        let result: Result<gold_export::GoldExportResult, ApiError> = Err(ApiError::from(
            GoldExportError::ClickHouse(ChError::Server(
                "Code: 60. DB::Exception: Unknown table (version 26.8.1.1)".to_owned(),
            )),
        ));
        let stored = stored_error(result.as_ref()).expect("a failed publish stores a sentence");
        assert!(
            stored.starts_with("The database request failed. Reference: "),
            "{stored}"
        );
        assert!(!stored.contains("Code: 60"), "{stored}");
        assert!(!stored.contains("26.8"), "{stored}");
        assert!(
            stored_error(Ok(&gold_export::GoldExportResult {
                namespace: "gold".to_owned(),
                table: "orders_rollup".to_owned(),
                format_version: 2,
                rows_exported: 1,
                snapshot_id: Some(1),
                exported_at_ms: Some(1_700_000_000_000),
                copy_exported_at_micros: Some(1_700_000_000_123_456),
            }))
            .is_none()
        );
    }

    /// `DATA-6` D7: a mart whose Iceberg table is another mart's
    /// latest-copy table is refused with the fixed sentence, as a 422 —
    /// the text names the mart and carries no upstream words (no catalog
    /// address, no HTTP detail), so it is safe to answer as-is.
    #[test]
    fn a_latest_copy_target_answers_the_fixed_sentence_as_a_422() {
        let err = ApiError::from(GoldExportError::TargetIsLatestCopy {
            mart: "x_latest".to_owned(),
        });
        assert_eq!(err.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let text = err.to_string();
        assert!(
            text.contains("x_latest"),
            "the sentence names the mart: {text}"
        );
        assert!(text.contains("latest-copy table"), "{text}");
        assert!(
            !text.to_lowercase().contains("iceberg catalog"),
            "no catalog address travels: {text}"
        );
        assert!(
            !text.to_lowercase().contains("http"),
            "no HTTP detail travels: {text}"
        );
    }

    /// `SEC-50` slice 2 T8 (M12): the publication body reads the mart (its
    /// content fingerprint counts the rows), so it is gated as the route's
    /// caller. A member of a tenant that does not own the shared catalog gets
    /// `SEC-20`'s 404, and the engine is asked nothing at all — not the
    /// fingerprint, not the parts.
    #[sqlx::test(migrations = "../../migrations")]
    async fn another_tenants_member_cannot_read_a_publication(
        pool: sqlx::PgPool,
    ) -> sqlx::Result<()> {
        use lakehouse_auth::PermissionSet;
        use uuid::Uuid;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        /// The tenant that owns the shared catalog in this deployment.
        const CATALOG_TENANT: &str = "11111111-1111-4111-8111-000000000001";
        /// Another tenant of the same deployment.
        const OTHER_TENANT: &str = "11111111-1111-4111-8111-000000000002";

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "meta": [], "data": [], "rows": 0
            })))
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
                .expect("#[sqlx::test] always targets a named database"),
        );
        let mut env = HashMap::new();
        env.insert("DATABASE_URL".to_owned(), url);
        env.insert("CH_URL".to_owned(), server.uri());
        env.insert("CATALOG_TENANT_ID".to_owned(), CATALOG_TENANT.to_owned());
        let state = AppState::new(Config::from_map(&env).unwrap());

        let person = Principal {
            id: PrincipalId::User(Uuid::from_u128(11)),
            tenant_ids: vec![OTHER_TENANT.parse().expect("a seeded tenant id")],
            display_name: "Other tenant".to_owned(),
            permissions: PermissionSet::parse("gold:export"),
            provider: "session".to_owned(),
            must_change_password: false,
            role_names: Vec::new(),
        };
        let result = publication(
            State(state),
            Path("orders_rollup".to_owned()),
            HeaderMap::new(),
            Query(ExportQuery::default()),
            Some(Extension(person)),
        )
        .await;

        let rejection = result.expect_err("the shared catalog is not this tenant's to read");
        assert_eq!(
            rejection.0.status(),
            StatusCode::NOT_FOUND,
            "SEC-20's 404, not a 403: {rejection:?}"
        );
        assert_eq!(
            rejection.0.to_string(),
            "Table not found or not available to your organisation: serving.orders_rollup"
        );
        assert!(
            server
                .received_requests()
                .await
                .expect("mock records requests")
                .is_empty(),
            "the refusal precedes the engine: no fingerprint and no parts read"
        );
        Ok(())
    }

    /// The `AppState` of a `wiremock` `ClickHouse` stand-in, with no live
    /// Postgres (the history write needs neither).
    fn state_with_clickhouse(url: &str) -> AppState {
        let mut env = HashMap::new();
        env.insert("DATABASE_URL".to_owned(), "not a postgres url".to_owned());
        env.insert("CH_URL".to_owned(), url.to_owned());
        AppState::new(Config::from_map(&env).unwrap())
    }

    /// How many rows the stand-in was asked to insert into the history table —
    /// the table's own `CREATE`/`ALTER` statements are not counted.
    async fn history_inserts(server: &wiremock::MockServer) -> usize {
        server
            .received_requests()
            .await
            .expect("mock records requests")
            .iter()
            .filter(|r| {
                String::from_utf8_lossy(&r.body).contains("INSERT INTO console.gold_export_run")
            })
            .count()
    }

    /// `DATA-56` D19 (review round 1, R3): with nothing publishing the mart, a
    /// failure before the per-mart lock leaves one failed run.
    #[tokio::test]
    async fn an_early_failure_with_no_publish_in_flight_is_recorded_once() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string("Ok.\n"))
            .mount(&server)
            .await;
        let state = state_with_clickhouse(&server.uri());
        let attempt = Attempt {
            state: &state,
            exists: true,
            zone: PublishZone::Gold,
            mart: "orders_rollup",
            triggered_by: "user:operator",
            started_at: time::OffsetDateTime::now_utc(),
        };
        let err = early_failure(
            &attempt,
            "10:1:2",
            ApiError::Unavailable("The database is unavailable.".to_owned()),
        )
        .await;
        assert_eq!(
            err.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "the caller's own error is returned unchanged"
        );
        assert_eq!(
            history_inserts(&server).await,
            1,
            "a failure before the export, with no publish in flight, is one failed run"
        );
    }

    /// `DATA-56` D19 (review round 1, R3): while a publish of the mart is in
    /// flight, a failure before the per-mart lock writes nothing — its row would
    /// be newer than the running publish's and hide its result, the harm the
    /// `409` avoids by recording nothing.
    #[tokio::test]
    async fn an_early_failure_while_a_publish_is_in_flight_is_not_recorded() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string("Ok.\n"))
            .mount(&server)
            .await;
        let state = state_with_clickhouse(&server.uri());
        let _in_flight = state
            .gold_export_locks
            .try_acquire(&zone_lock_key(PublishZone::Gold, "orders_rollup"))
            .await
            .expect("no publish of the mart is running yet");
        let attempt = Attempt {
            state: &state,
            exists: true,
            zone: PublishZone::Gold,
            mart: "orders_rollup",
            triggered_by: "user:operator",
            started_at: time::OffsetDateTime::now_utc(),
        };
        let err = early_failure(
            &attempt,
            "",
            ApiError::Unavailable("The database is unavailable.".to_owned()),
        )
        .await;
        assert_eq!(
            err.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "the caller still gets its own error"
        );
        assert_eq!(
            history_inserts(&server).await,
            0,
            "the publish in flight records its own run; a row here would hide its result"
        );
    }

    #[tokio::test]
    async fn unchanged_since_last_export_reason_fails_closed_on_read_error() {
        let mut env = HashMap::new();
        env.insert("DATABASE_URL".to_owned(), "not a postgres url".to_owned());
        env.insert("CLICKHOUSE_URL".to_owned(), "http://127.0.0.1:1".to_owned());
        let state = AppState::new(Config::from_map(&env).unwrap());
        let result =
            unchanged_since_last_export_reason(&state, "orders", PublishZone::Gold, Some("10:1:2"))
                .await;
        assert!(
            result.is_err(),
            "ClickHouse failure must surface as an error, never a silent skip"
        );
        assert!(
            // SEC-11: an unreachable engine is a 503 through `ch_error`, not
            // the 422 the removed `From<ChError> for ApiError` produced.
            matches!(result.unwrap_err(), ApiError::Unavailable(_)),
            "an unreachable ClickHouse is classified as Unavailable"
        );
    }
}

#[cfg(test)]
mod zone_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn an_absent_or_gold_zone_is_gold() {
        assert_eq!(parse_zone(None).unwrap(), PublishZone::Gold);
        assert_eq!(parse_zone(Some("gold")).unwrap(), PublishZone::Gold);
        assert_eq!(parse_zone(Some("serving")).unwrap(), PublishZone::Gold);
        assert_eq!(parse_zone(Some("silver")).unwrap(), PublishZone::Silver);
    }

    #[test]
    fn an_unknown_zone_answers_a_fixed_message_that_does_not_echo_it() {
        let err = parse_zone(Some("<script>alert(1)</script>")).unwrap_err();
        assert_eq!(err.status(), axum::http::StatusCode::BAD_REQUEST);
        let text = err.to_string();
        assert_eq!(
            text,
            "invalid zone: expected one of silver, gold or serving"
        );
        assert!(!text.contains("script"), "{text}");
    }

    #[test]
    fn the_single_flight_lock_is_scoped_by_zone_and_mart() {
        assert_eq!(zone_lock_key(PublishZone::Gold, "orders"), "gold:orders");
        assert_eq!(
            zone_lock_key(PublishZone::Silver, "orders"),
            "silver:orders"
        );
        assert_ne!(
            zone_lock_key(PublishZone::Silver, "orders"),
            zone_lock_key(PublishZone::Gold, "orders")
        );
    }

    #[test]
    fn the_read_back_body_names_the_requested_zone_and_namespace() {
        let silver = read_back_body_for_zone("orders", None, PublishZone::Silver);
        assert_eq!(silver["zone"], "silver");
        assert_eq!(silver["namespace"], "silver");
        assert!(!silver.is_null());
        assert_eq!(silver["published"], false);

        let gold = read_back_body("orders", None);
        assert_eq!(gold["zone"], "gold");
        assert_eq!(gold["namespace"], lakehouse_iceberg::gold::GOLD_NAMESPACE);
    }

    #[tokio::test]
    async fn silver_and_gold_exports_of_the_same_mart_can_run_concurrently() {
        let locks = crate::gold_lock::MartLocks::default();
        let silver = locks
            .try_acquire(&zone_lock_key(PublishZone::Silver, "orders"))
            .await
            .expect("the Silver export takes its own lock");
        let gold = locks
            .try_acquire(&zone_lock_key(PublishZone::Gold, "orders"))
            .await
            .expect("the Gold export is not blocked by the Silver one");
        assert!(
            locks
                .try_acquire(&zone_lock_key(PublishZone::Gold, "orders"))
                .await
                .is_err(),
            "a second Gold export still conflicts"
        );
        drop(silver);
        drop(gold);
    }
}
