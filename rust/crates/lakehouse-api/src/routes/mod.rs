//! Route mounting.
//!
//! Mounts the health check, the five read-only domains (catalog, overview,
//! ops, governance, storage), the write-side domains (alerts, query,
//! dashboard, ...), and — new in Phase 2 — the Postgres-backed `identity`
//! domain under `/api/identity/*`.

pub(crate) mod agents;
pub(crate) mod agents_routes;
pub(crate) mod ai;
// `SEC-91` (`LH-EXTRA-12`): unified alert visibility, target hiding, incident
// filtering, and test-run authorization across every alert surface.
pub(crate) mod alert_scope;
mod alerts;
// `SEC-20` (plan 100): the ONE place that turns a caller's reach into the
// audit trail's tenant rule, so every reader of the trail narrows the same
// way.
mod audit_events;
pub(crate) mod audit_scope;
pub mod auth;
pub(crate) mod auth_routes;
// `DATA-42` D7: the `ClickHouse` registry fixture the readers' tests share
// (`governance`, `overview`, `storage`, `lineage`, `catalog_profile`).
// Test-only, so it is declared `#[cfg(test)]` and never reaches a build.
#[cfg(test)]
pub(crate) mod bronze_registry_fixture;
mod chart_alerts;
// `pub(crate)`, not private: `crate::pipeline_lag` (BLD-2) reads
// `authored_pipelines::job_name` to name the job a lag run launches, and
// re-deriving the `authored__<id>` mapping in a second place is exactly
// the drift the one definition exists to prevent.
pub(crate) mod authored_pipelines;
pub(crate) mod authored_pipelines_routes;
mod calc_fields;
mod capture_lag;
pub(crate) mod capture_lag_routes;
// `pub(crate)`, not private: `main.rs` starts the background build of the
// catalog search copy at start-up (`DATA-41` D4), so it names
// `catalog::spawn_startup_search_copy`.
pub(crate) mod catalog;
mod catalog_drop;
mod catalog_governance;
mod catalog_grants;
mod catalog_profile;
mod catalog_query;
mod catalog_restore;
pub(crate) mod catalog_routes;
// `pub(crate)`, not private: `crate::catalog_search_cache` holds the
// prepared search index (`DATA-41` D2), so the type it holds has to be
// nameable from outside this module.
pub(crate) mod catalog_search;
mod catalog_source;
mod connector_discovery;
mod connector_oauth;
mod connector_runs;
mod connectors;
pub(crate) mod connectors_routes;
mod dashboard;
pub(crate) mod dashboard_access;
// `pub` only so the route test can build its expected 403 body from `SERVICE_REFUSED`
// instead of a second copy of the sentence (BI-19 E, PR #250 CI).
pub mod dashboard_comments;
mod dashboard_file;
mod dashboard_folders;
pub(crate) mod dashboard_organise;
pub(crate) mod dashboard_reports;
mod dashboard_sources;
pub(crate) mod dashboard_templates;
pub(crate) mod drill;
mod embed;
mod frame_check;
mod pdf_export;
pub mod public_links;
mod render;
pub mod report_runner;
mod reports;
// DATA-10 review SHOULD-FIX 1: route modules stay private; tests call gold_export_history
mod gold;
mod governance;
pub(crate) mod governance_routes;
mod hierarchies;
mod home;
mod identity;
pub(crate) mod identity_routes;
// DATA-5 / ADR 0016: the door outside tools read published Gold tables
// through. Its own router, because its routes answer in the Iceberg
// error shape rather than the console's. `pub(crate)`, because
// `crate::gold_export` names the principal it grants the `gold`
// namespace to (ADR 0016 point 3).
pub(crate) mod iceberg_door;
mod knowledge;
pub(crate) mod knowledge_routes;
mod lakehouse;
pub(crate) mod lakehouse_routes;
pub(crate) mod layers;
mod lineage;
mod load_alerts;
mod maps;
pub(crate) mod maps_routes;
pub(crate) mod metrics;
mod notifications;
mod ops;
mod overview;
pub(crate) mod overview_routes;
pub(crate) mod params;
// The picture route's drain (`ADM-2`, plan adm-120): reads the request body
// an early answer left behind, so the client is not left writing into a
// closed connection. See the module's own doc comment.
mod picture_drain;
pub(crate) mod pipeline_chain;
pub(crate) mod pipeline_chain_routes;
mod pipeline_preview;
pub(crate) mod pipeline_preview_routes;
pub(crate) mod pipeline_publish;
mod pipelines;
pub(crate) mod pipelines_routes;
mod quality;
mod quality_anomaly;
mod quality_incidents;
mod quality_load;
mod quality_schedules;
mod query_cancel;
mod query_limits;
mod query_pin;
// `pub(crate)`, not private: `SEC-50`'s shared tenant gate
// (`query::gate_statement` and `query::GateActor`) is asked by every site
// that runs a statement through the policy rewrite — the query path, the
// authored pipelines, the Gold export, and (from slice 2) the dashboards,
// the embeds, the public links and the alerts. A second copy of the reach
// logic in a second place is exactly the drift the one definition exists
// to prevent (`AGENTS.md` rule 4).
pub(crate) mod query;
// The trash sweep is started by the binary's `main`, and the library
// target has no caller of its own: the re-export is what keeps the
// function reachable there, so no build calls it dead code.
pub use query::spawn_saved_query_trash_sweep;
mod saved_queries;
mod schema_changes;
pub(crate) mod schema_versions;
mod settings;
mod storage;
pub(crate) mod storage_routes;
pub(crate) mod support;
// `pub(crate)`, because `crate::upload_convert` (the child process's
// protocol) needs this module's own sentences: a file that is too large is
// refused with the same words wherever it is noticed (`SEC-22` D4).
pub(crate) mod uploads;
pub(crate) mod uploads_routes;
mod usage;

use std::time::Duration;

use axum::Router;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::StatusCode;
use axum::middleware::{Next, from_fn, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use lakehouse_core::ApiError;
use serde::Serialize;

use crate::json::ApiJson;
use crate::policy::auth_gate;
use crate::state::AppState;
use crate::upstream_error;

/// The sentence a query string the route cannot read is told.
///
/// One sentence for every route that refuses a query string its extractor
/// could not read — the saved-query list, the query history, the result
/// download and the uploads. The route's own words, never the extractor's:
/// a response never carries a library's rendering of the caller's request.
pub(crate) const QUERY_STRING_UNREADABLE: &str = "The query string could not be read.";

/// A failure of an exported file, reported under a reference with a fixed
/// sentence (`SEC-11`). The `ctx` names the operation in the log and the
/// words the caller reads, so each surface keeps its own.
pub(crate) fn export_failure(
    ctx: &upstream_error::Context,
    err: &crate::export::ExportError,
) -> ApiError {
    match err {
        crate::export::ExportError::Source(ch) => upstream_error::ch_error(ctx, ch),
        other => upstream_error::internal_error(&upstream_error::SERVICE, other),
    }
}

/// Default per-request timeout, used for every route whose TypeScript
/// handler does not declare `export const maxDuration` (most of them — see
/// [`route_timeout`]).
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// `/api/uploads`'s timeout. `POST /api/uploads` receives up to 50 MB
/// ([`uploads::MAX_UPLOAD_BYTES`]) before it can answer, and a request that is
/// still sending when the deadline passes is cut off mid-file. Five minutes
/// lets a slow link finish: it is a bound for a slow link, not a measurement
/// (50 MiB is about 84 seconds at 5 Mbit/s, which is arithmetic, and nothing
/// here measured any link). `GET /api/uploads` shares the path and so the
/// bound; the per-upload routes (`/api/uploads/{id}*`) keep the default.
const UPLOAD_REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

/// The chart and table downloads' timeout (`BI-1` review fix (BLOCKER) R2). The
/// stream from `ClickHouse` has 300 seconds (`export::EXPORT_TIMEOUT`) and its
/// query 280 (`max_execution_time`), then the file is written and sent; the 60
/// second default cut a long export with a bare `request timeout`. Ten seconds
/// above the stream, so the sentence the export itself gives wins.
const EXPORT_REQUEST_TIMEOUT: Duration = Duration::from_secs(310);

/// The PDF route's timeout (`BI-1` review fix (BLOCKER) R2): the wait for a
/// free slot ([`crate::pdf::PDF_SLOT_WAIT`]), the client's 70 seconds with
/// Gotenberg, and ten seconds for the token, the audit and the answer.
const PDF_REQUEST_TIMEOUT: Duration = Duration::from_secs(60 + 70 + 10);

/// Per-route request timeout, mirroring each TypeScript handler's `export
/// const maxDuration` (grep of every `src/app/api/**/route.ts`):
///
/// | route                          | TS `maxDuration` |
/// |---------------------------------|------------------|
/// | `/api/ai/chat`                  | 120              |
/// | `/api/ai/tool`                  | 60 (review round 1 R3: the longest configured limit + 15, like a save — the assistant's confirmed saves run under the limit here, see [`deadline_for`]) |
/// | `/api/alerts/run`               | 60               |
/// | `/api/query/run`                | 60 (BI-5: the longest configured limit + 15, see [`deadline_for`]) |
/// | `/api/dashboard/specs`, `/api/dashboard/specs/preview` | 60 (BI-45: the longest configured limit + 15, see [`deadline_for`]) |
/// | `/api/dashboard/sources/preview` | 60 (BI-45: twice the longest configured limit + 15, see [`deadline_for`]) |
/// | board routes (`/api/dashboard`, `/api/embed/*`, `/api/public/dashboard/*`, `/api/render/data`) | 60 (BI-5: an outer cap of 35 minutes, see [`deadline_for`]) |
/// | `/api/query/run/{id}/download`   | no TS handler (QS-2: an outer cap of 35 minutes, see [`crate::query_limits::BOARD_DEADLINE_CAP`]) |
/// | everything else (no export)     | [`DEFAULT_REQUEST_TIMEOUT`] (60) |
///
/// `/api/uploads` has no TypeScript handler to mirror and takes
/// [`UPLOAD_REQUEST_TIMEOUT`] (300), for the reason given there.
///
/// The timeout is NOT uniform in the TypeScript — `ai/chat`'s 120s covers
/// a legitimate multi-round LLM tool loop that a blanket 60s bound would
/// 408 mid-flight. Matched on `req.uri().path()`
/// before route dispatch, so path params (`/api/catalog/{id}`, ...) never
/// need to appear here — none of the parameterized routes declare a
/// non-default `maxDuration` today.
fn route_timeout(path: &str) -> Duration {
    match path {
        "/api/ai/chat" => *AI_CHAT_TIMEOUT,
        "/api/uploads" | "/api/maps" => UPLOAD_REQUEST_TIMEOUT,
        // BI-19 part D: an import checks and runs each of up to 200 charts, so it
        // gets the export deadline too.
        "/api/dashboard/chart-export" | "/api/dashboard/table-export" | "/api/dashboard/import" => {
            EXPORT_REQUEST_TIMEOUT
        }
        // BI-18 part D (T3): starting from a template writes up to 200 charts,
        // as an import does.
        other if other.starts_with("/api/dashboard/templates/") && other.ends_with("/use") => {
            EXPORT_REQUEST_TIMEOUT
        }
        // QS-2: a download of a whole result writes a file that can be
        // gigabytes, so it gets the same outer bound as a board.
        other if other.starts_with("/api/query/run/") && other.ends_with("/download") => {
            crate::query_limits::BOARD_DEADLINE_CAP
        }
        "/api/dashboard/export/pdf" => PDF_REQUEST_TIMEOUT,
        // BI-18 part D (T2): a report's PDF waits for the same slot and renderer.
        other if other.starts_with("/api/dashboard/reports/") && other.ends_with("/pdf") => {
            PDF_REQUEST_TIMEOUT
        }
        // RPT-1: "Send now" makes the PDF and the chart files in the request,
        // so it gets the longest export deadline.
        other if other.starts_with("/api/reports/subscriptions/") && other.ends_with("/send") => {
            EXPORT_REQUEST_TIMEOUT
        }
        other if is_upload_part_path(other) => UPLOAD_REQUEST_TIMEOUT,
        other if is_discovery_path(other) => DISCOVERY_REQUEST_TIMEOUT,
        _ => DEFAULT_REQUEST_TIMEOUT,
    }
}

/// The routes whose queries run under the administrator's time limit
/// (`BI-5`): their deadline follows the limit instead of the fixed 60 s.
///
/// `BI-45` (QA `LH-BI-5-01`): saving a chart and previewing one run its
/// statement under the limit too, so these three join it — without that, the
/// fixed 60-second deadline fires before the default limit can be reported.
/// `GET`/`DELETE` on `/api/dashboard/specs` share the path and so the bound;
/// they send no long statement, so the longer bound changes nothing for them.
///
/// `/api/ai/tool` joins them (`BI-45` review round 1, R3): the assistant drafts
/// `create_chart`, `update_chart`, `format_chart` and `move_chart`, and the
/// Confirm button executes the draft through this route, which awaits
/// `tools::run_tool` in the request task. With the fixed 60-second deadline the
/// default limit (60 s) could never be reported there: the engine answered
/// `TIMEOUT_EXCEEDED` after the route had already ended in "request timeout",
/// and the tool's `{ "error": <sentence>, "limit": … }` never reached the
/// model or the person.
fn limit_bearing(path: &str) -> bool {
    path == "/api/query/run"
        || path == "/api/dashboard/specs"
        || path == "/api/dashboard/specs/preview"
        || path == "/api/dashboard/sources/preview"
        || path == "/api/ai/tool"
        || is_board_path(path)
}

/// The routes that answer a whole board: tiles run six at a time, so one can
/// need several rounds of the time limit.
///
/// `BI-5` review S1: only the routes that run a whole board's tiles. The embed
/// frame and values routes and a public link's `unlock` run no tile, so they
/// keep the ordinary deadline.
fn is_board_path(path: &str) -> bool {
    path == "/api/dashboard"
        || path == "/api/render/data"
        // BI-18 part D (T1): reading a report reads up to 30 charts, each
        // under the board deadline of its own dashboard read.
        || path
            .strip_prefix("/api/dashboard/reports/")
            .is_some_and(|id| !id.is_empty() && !id.contains('/'))
        || path == "/api/embed/data"
        || path
            .strip_prefix("/api/public/dashboard/")
            .is_some_and(|token| !token.is_empty() && !token.contains('/'))
}

/// The deadline of `path` given the install's longest configured time limit
/// (`None`: not read, or not readable, which keeps [`route_timeout`]).
///
/// `BI-5` plan D4 says a limit-bearing route gets that limit plus 15 s, and
/// that a board's deadline is `ceil(tiles / 6) x limit + 15 s` computed in the
/// handler (which answers the finished tiles and marks the rest "not reached
/// in time"). The two cannot both be the middleware's: a deadline of one limit
/// would cut a two-round board before its handler could answer. So the
/// middleware gives `/api/query/run` the limit plus 15 s, and a board route
/// the 35-minute cap as an outer bound, leaving the handler's own deadline
/// (`query_limits::board_deadline`) the one that decides.
///
/// `BI-45` (QA `LH-BI-5-01`): the SQL source preview runs its source TWICE
/// with a chart — the row read, then the chart's own statement — so its
/// deadline is twice the longest limit plus the margin; with one limit it
/// would cut the second statement before the limit could be reported.
///
/// `BI-45` review round 1 R3: `/api/ai/tool` takes the same limit plus margin
/// as a save, because the assistant's confirmed saves run there.
fn deadline_for(path: &str, longest: Option<Duration>) -> Duration {
    match longest {
        Some(_) if is_board_path(path) => crate::query_limits::BOARD_DEADLINE_CAP,
        Some(longest) if path == "/api/dashboard/sources/preview" => longest
            .saturating_mul(2)
            .saturating_add(crate::query_limits::DEADLINE_MARGIN),
        Some(longest) if limit_bearing(path) => {
            longest.saturating_add(crate::query_limits::DEADLINE_MARGIN)
        }
        _ => route_timeout(path),
    }
}

/// Whether `path` is `/api/uploads/{id}/parts/{n}`: one 8 MiB piece of a
/// chunked upload (`DATA-17`). It gets [`UPLOAD_REQUEST_TIMEOUT`], not the
/// default 60 s, which would cut an 8 MiB piece off on a link slower than about
/// 1 Mbit/s; the other `/api/uploads/{id}*` routes keep the default.
fn is_upload_part_path(path: &str) -> bool {
    path.strip_prefix("/api/uploads/")
        .map(|rest| rest.split('/').collect::<Vec<_>>())
        .is_some_and(|segments| {
            matches!(segments.as_slice(), [id, "parts", n] if !id.is_empty() && !n.is_empty())
        })
}

/// `/api/connectors/{id}/discovery/{kind}`'s timeout (`SRC-13` decision D9): the
/// listing call's own limit is 120 seconds (`connector_listing::LIST_TIMEOUT`), so
/// the request that carries it may take a few seconds more to answer. The route
/// does a bounded amount of work (one connection, one or two queries, a bounded
/// bucket scan), so the longer deadline is not an open door.
const DISCOVERY_REQUEST_TIMEOUT: Duration = Duration::from_secs(130);

/// Whether `path` is `/api/connectors/{id}/discovery/list` or `.../preview`.
fn is_discovery_path(path: &str) -> bool {
    path.strip_prefix("/api/connectors/")
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(id, tail)| {
            !id.is_empty() && matches!(tail, "discovery/list" | "discovery/preview")
        })
}

/// `/api/ai/chat`'s timeout: `AI_CHAT_TIMEOUT_SECS` when set, else 120s.
///
/// 120s fits a hosted model. A small model served on CPU (an on-prem
/// deployment without a GPU) needs several minutes for one multi-round
/// tool loop: measured on a 8-core CPU, `qwen3:4b` under Ollama took 37s
/// to answer "say ok" alone, so every copilot turn with that model timed
/// out at 120s. An operator who chooses such a model can raise the bound;
/// nothing else changes. Read once, like `tenant.rs`'s deployment labels.
static AI_CHAT_TIMEOUT: std::sync::LazyLock<Duration> = std::sync::LazyLock::new(|| {
    chat_timeout_from(std::env::var("AI_CHAT_TIMEOUT_SECS").ok().as_deref())
});

/// Parses `AI_CHAT_TIMEOUT_SECS`: whole seconds, clamped to 30..=1800 so a
/// typo can neither make every chat time out nor hold a connection for
/// hours. Unset, empty or unparseable -> the 120s default.
fn chat_timeout_from(raw: Option<&str>) -> Duration {
    raw.map(str::trim)
        .and_then(|s| s.parse::<u64>().ok())
        .map_or(Duration::from_secs(120), |secs| {
            Duration::from_secs(secs.clamp(30, 1800))
        })
}

/// Build the application router with `state` threaded through every
/// handler. See this function's original placement doc comment above
/// [`pipelines::routes`] for the `/api/governance/lineage` static-vs-capture
/// routing note; this one-liner exists only to satisfy `missing_docs` now
/// that the `lakehouse-api` library target (`src/lib.rs`) makes `routes` a
/// `pub mod`, and this the crate's one public router constructor.
// OPS-31 deviation, recorded for the planner: the flat groups still in this
// function - usage, alerts, gold, ops, query, dashboards and the other inline
// feature groups - stay here because they are position-sensitive or were
// deliberately deferred, so the split stays mechanical and short under the
// OPS-31 file freeze. The byte-level route-policy snapshot fixture still
// guards every registration in this function.
#[allow(
    clippy::too_many_lines,
    reason = "a flat list of `.route(...)` registrations; splitting further \
              would scatter the route table across more sub-routers with \
              no independent reuse, hurting rather than helping the \
              'read the whole map in one place' goal `pipelines::routes`/ \
              `storage::routes`/etc. already serve for the larger groups"
)]
pub fn router(state: AppState) -> Router {
    // Every route and merged sub-router above `gated` below; the layers that
    // gate and bound them live in one place there (Task 3.2, `SEC-72`).
    let routes = Router::new()
        .route("/health", get(health))
        .route("/health/ready", get(ready))
        .route("/api/catalog", get(catalog::list))
        // Registered before `/{id}`: axum prefers static segments over
        // params, but keeping them adjacent in this order makes it obvious
        // that `query` is a literal path and not an asset called "query".
        .route("/api/catalog/query", get(catalog::query))
        .route("/api/catalog/{id}", get(catalog::detail))
        .route("/api/catalog/{id}/profile", get(catalog_profile::profile))
        .route("/api/catalog/{id}/sample", get(catalog::sample))
        .route(
            "/api/catalog/{id}/annotation",
            get(catalog::get_annotation).put(catalog::put_annotation),
        )
        .route(
            "/api/catalog/{id}/certification",
            put(catalog::put_certification),
        )
        // The semantic layer: a table's and a column's plain-words
        // description. `{asset}` is `serving.<table>` or `silver.<table>`;
        // the dot stays inside one path segment.
        .route("/api/semantic", get(ai::semantic_api::list))
        .route(
            "/api/semantic/{asset}",
            get(ai::semantic_api::get_asset).put(ai::semantic_api::put_entry),
        )
        .merge(catalog_routes::routes())
        .route("/api/overview", get(overview::get).post(overview::refresh))
        .merge(overview_routes::routes())
        // `/api/ops/logs` is a literal segment registered ahead of the
        // `/api/ops/{kind}` wildcard below (WS5 item G1) -- axum matches a
        // static segment over a path parameter when both are registered,
        // same precedent as `/api/governance/lineage`-before-`{kind}`.
        .route("/api/ops/logs", get(ops::logs))
        .route("/api/ops/{kind}", get(ops::get))
        .route(
            "/api/ops/workloads/{id}/cancel",
            axum::routing::post(ops::cancel_workload),
        )
        // OPS-8 part B: the Usage page's sums, their CSV file and the rates.
        // Static paths of their own, so no `{kind}` capture sees them.
        .route("/api/usage/queries", get(usage::queries))
        .route("/api/usage/queries/export", get(usage::export))
        .route(
            "/api/usage/rates",
            get(usage::list_rates).post(usage::create_rate),
        )
        // OPS-8 part C: the size of every layer, for the platform operator.
        .route("/api/usage/storage", get(usage::storage))
        .merge(governance_routes::routes())
        .route(
            "/api/governance/{kind}",
            get(governance::get).post(governance::create_rule),
        )
        .merge(storage_routes::routes())
        .merge(lakehouse_routes::routes())
        // DATA-5 / ADR 0016: the door for outside readers. Merged LAST
        // among the domain routers because it owns a catch-all under
        // `/api/iceberg`, and a catch-all is only unambiguous while no
        // other router claims a path under that prefix.
        .merge(iceberg_door::router())
        .route(
            "/api/alerts",
            get(alerts::list)
                .post(alerts::create)
                .put(alerts::update)
                .delete(alerts::delete),
        )
        .route("/api/alerts/status", get(alerts::status))
        // `BI-43` D1: a person's own alerts on one chart, for the chart's alert
        // dialog; `GET /api/alerts` itself still needs `alert:read`.
        .route("/api/alerts/mine", get(alerts::mine))
        // `BI-40` D1: a person's door for one rule, next to the scheduler's
        // (`/api/alerts/run`, unchanged, still behind `check_run_token`).
        .route("/api/alerts/test", post(alerts::test_one))
        .route("/api/alerts/run", get(alerts::run).post(alerts::run))
        .route(
            "/api/gold/export/{mart}",
            get(gold::read_back).post(gold::export),
        )
        .route("/api/gold/exports", get(gold::exports))
        .route("/api/gold/export/{mart}/consumers", get(gold::consumers))
        // DATA-66 D7: the authored op's ask, right after its write. The
        // longer path is registered beside the export route; POLICY_TABLE
        // mirrors it below.
        .route(
            "/api/gold/export/{mart}/after-write",
            axum::routing::post(gold::after_write),
        )
        // DATA-1: per-mart publish-to-Iceberg switches — the scheduler's
        // list of enabled marts, and the per-mart switch the asset page
        // flips. POLICY_TABLE mirrors both paths below.
        .route("/api/gold/publications", get(gold::publications))
        // DATA-66 D8: the watcher's once-per-15-s question — which
        // publications are due now. POLICY_TABLE mirrors the path below.
        .route("/api/gold/sync-due", get(gold::sync_due))
        .route(
            "/api/gold/export/{mart}/publication",
            get(gold::publication).put(gold::set_publication),
        )
        .route("/api/query/run", axum::routing::post(query::run))
        .route("/api/query/estimate", axum::routing::post(query::estimate))
        .route(
            "/api/query/saved",
            get(query::list_saved).post(query::create_saved),
        )
        // QS-3: the saved-query surface. Every route is `query:read` at
        // the gate; the level the caller holds on the item (view, edit or
        // manage) is checked in the handler. A route that moves or shares,
        // or deletes a folder, needs `manage`; deleting or restoring a
        // query needs `edit`. An item the caller may not see is a 404,
        // never a 403 (no existence leak).
        .route(
            "/api/query/saved/{id}",
            get(saved_queries::get_saved)
                .patch(saved_queries::patch_saved)
                .delete(saved_queries::delete_saved),
        )
        .route(
            "/api/query/saved/{id}/duplicate",
            post(saved_queries::duplicate_saved),
        )
        .route(
            "/api/query/saved/{id}/restore",
            post(saved_queries::restore_saved),
        )
        .route("/api/query/saved-trash", get(saved_queries::list_trash))
        .route(
            "/api/query/saved/{id}/versions",
            get(saved_queries::list_versions),
        )
        .route(
            "/api/query/saved/{id}/versions/{version}/revert",
            post(saved_queries::revert_version),
        )
        .route(
            "/api/query/folders",
            get(saved_queries::list_folders).post(saved_queries::create_folder),
        )
        .route(
            "/api/query/folders/{id}",
            axum::routing::patch(saved_queries::patch_folder).delete(saved_queries::delete_folder),
        )
        // QS-3: the sharing surface. A query's access list is read at
        // `manage` on the item -- reading who else has access is part of
        // sharing -- while a folder's is read from `edit` up (`#416`): the
        // save and move dialogs tell a person who may put a query into a
        // folder who it is shared with. Both lists are written with
        // `manage`, and the grantee search answers with the people and
        // the roles of the caller's organisation.
        .route(
            "/api/query/saved/{id}/access",
            get(saved_queries::get_query_access).put(saved_queries::put_query_access),
        )
        .route(
            "/api/query/folders/{id}/access",
            get(saved_queries::get_folder_access).put(saved_queries::put_folder_access),
        )
        .route("/api/query/grantees", get(saved_queries::search_grantees))
        .route("/api/query/history", get(query::list_history))
        .route("/api/query/run/{id}/download", get(query::download))
        .route("/api/query/scheduling", get(query::scheduling))
        .merge(pipelines_routes::routes())
        .route("/api/dashboard", get(dashboard::get))
        .route(
            "/api/dashboard/specs",
            get(dashboard::specs_list)
                .post(dashboard::specs_create)
                .put(dashboard::specs_update)
                .delete(dashboard::specs_delete),
        )
        .route(
            "/api/dashboard/specs/preview",
            axum::routing::post(dashboard::specs_preview),
        )
        .route(
            "/api/dashboard/boards",
            get(dashboard::boards_list)
                .post(dashboard::boards_create)
                .put(dashboard::boards_update)
                .delete(dashboard::boards_delete),
        )
        .route(
            "/api/dashboard/folders",
            get(dashboard_folders::list)
                .post(dashboard_folders::create)
                .put(dashboard_folders::update)
                .delete(dashboard_folders::delete),
        )
        .route(
            "/api/dashboard/personal",
            axum::routing::post(dashboard_folders::personal),
        )
        .route(
            "/api/dashboard/versions",
            get(dashboard_organise::versions_list),
        )
        .route(
            "/api/dashboard/versions/revert",
            axum::routing::post(dashboard_organise::revert),
        )
        .route("/api/dashboard/trash", get(dashboard_organise::trash_list))
        .route(
            "/api/dashboard/trash/restore",
            axum::routing::post(dashboard_organise::trash_restore),
        )
        .route(
            "/api/dashboard/shortcuts",
            get(dashboard_organise::shortcuts),
        )
        .route(
            "/api/dashboard/favourites",
            axum::routing::put(dashboard_organise::favourite_set),
        )
        .route(
            "/api/dashboard/recent",
            axum::routing::post(dashboard_organise::recent_touch),
        )
        .route(
            "/api/dashboard/search",
            get(dashboard_organise::search_names),
        )
        .route(
            "/api/dashboard/sources",
            get(dashboard_sources::list)
                .post(dashboard_sources::create)
                .put(dashboard_sources::update)
                .delete(dashboard_sources::delete),
        )
        .route(
            "/api/dashboard/sources/preview",
            axum::routing::post(dashboard_sources::preview),
        )
        .route(
            "/api/dashboard/calc-fields",
            get(calc_fields::list_guarded)
                .post(calc_fields::create)
                .put(calc_fields::update)
                .delete(calc_fields::delete),
        )
        .route(
            "/api/dashboard/calc-fields/validate",
            axum::routing::post(calc_fields::validate),
        )
        .route(
            "/api/dashboard/calc-fields/functions",
            get(calc_fields::functions),
        )
        .route(
            "/api/dashboard/metrics",
            get(metrics::list_guarded)
                .post(metrics::create)
                .put(metrics::update)
                .delete(metrics::delete),
        )
        .route(
            "/api/dashboard/metrics/validate",
            axum::routing::post(metrics::validate),
        )
        .route("/api/dashboard/metrics/{id}/usage", get(metrics::usage))
        .route(
            "/api/dashboard/segments",
            get(metrics::list_segments_guarded)
                .post(metrics::create_segment)
                .put(metrics::update_segment)
                .delete(metrics::delete_segment),
        )
        .route(
            "/api/dashboard/hierarchies",
            get(hierarchies::list_guarded)
                .post(hierarchies::create)
                .put(hierarchies::update)
                .delete(hierarchies::delete),
        )
        .route(
            "/api/dashboard/params",
            get(params::list_guarded)
                .post(params::create)
                .put(params::update)
                .delete(params::delete),
        )
        .route("/api/dashboard/fields", get(dashboard::fields))
        .route(
            "/api/dashboard/join-suggestions",
            get(dashboard::join_suggestions),
        )
        .route("/api/dashboard/records", get(dashboard::records))
        .route("/api/dashboard/values", get(dashboard::values))
        .route("/api/dashboard/export", get(dashboard::export))
        // BI-19 part D (plan D14): a dashboard file in, with a mapping preview.
        .route(
            "/api/dashboard/import/preview",
            axum::routing::post(dashboard_file::import_preview),
        )
        .route(
            "/api/dashboard/import",
            axum::routing::post(dashboard_file::import),
        )
        .route("/api/dashboard/table-export", get(dashboard::table_export))
        .route("/api/dashboard/chart-export", get(dashboard::chart_export))
        // BI-72 (D3): whether a web-page card's site allows being framed.
        .route("/api/dashboard/frame-check", get(frame_check::frame_check))
        // BI-14 (D1): where a chart comes from. `lineage:read` (owner decision Q6).
        .route(
            "/api/dashboard/charts/{id}/lineage",
            get(lineage::charts::chart_lineage),
        )
        .route("/api/dashboard/export/pdf", get(pdf_export::export_pdf))
        // BI-18 part D (T1): reports, written pages with live charts.
        .route(
            "/api/dashboard/reports",
            get(dashboard_reports::list).post(dashboard_reports::create),
        )
        .route(
            "/api/dashboard/reports/{id}",
            get(dashboard_reports::get)
                .put(dashboard_reports::update)
                .delete(dashboard_reports::delete),
        )
        // BI-18 part D (T2): a report as a server-made PDF.
        .route(
            "/api/dashboard/reports/{id}/pdf",
            get(pdf_export::export_report_pdf),
        )
        // BI-18 part D (T3): dashboard templates.
        .route(
            "/api/dashboard/templates",
            get(dashboard_templates::list).post(dashboard_templates::save),
        )
        .route(
            "/api/dashboard/templates/{id}",
            axum::routing::delete(dashboard_templates::delete),
        )
        .route(
            "/api/dashboard/templates/{id}/use",
            axum::routing::post(dashboard_templates::use_template),
        )
        .route("/api/dashboard/embed-info", get(dashboard::embed_info))
        .route("/api/embed/data", axum::routing::post(embed::data))
        .route("/api/render/data", axum::routing::post(render::data))
        // BI-42: one image card's picture for the print view, behind the render token.
        .route("/api/render/image", get(render::image))
        // BI-36: the print view's uploaded maps, behind the same render token
        // as the data.
        .route(
            "/api/render/maps/{id}/geojson",
            axum::routing::post(render::map_geojson),
        )
        // RPT-1 (D7): scheduled reports. Authorisation beyond `dashboard:read`
        // (owner or administrator, download right) is in the handlers.
        .route(
            "/api/reports/subscriptions",
            get(reports::list).post(reports::create),
        )
        .route(
            "/api/reports/subscriptions/{id}",
            get(reports::get)
                .put(reports::update)
                .delete(reports::delete),
        )
        .route(
            "/api/reports/subscriptions/{id}/send",
            axum::routing::post(reports::send_now),
        )
        .route(
            "/api/reports/subscriptions/{id}/deliveries",
            get(reports::deliveries),
        )
        .route("/api/reports/recipients", get(reports::recipients))
        .route(
            "/api/embed/frame",
            axum::routing::post(embed::frame_origins),
        )
        // BI-26 (D5): the dropdown values of an editable filter, token-gated.
        .route("/api/embed/values", axum::routing::post(embed::values))
        // BI-26 (D8): each filter's embed mode.
        .route(
            "/api/dashboard/embed-settings",
            axum::routing::put(embed::put_settings),
        )
        .route(
            "/api/dashboard/embed-revoke",
            axum::routing::post(embed::revoke_token),
        )
        .route(
            "/api/public/dashboard/{token}",
            get(embed::public_dashboard),
        )
        // BI-19 part A (D4): the password of a public link.
        .route(
            "/api/public/dashboard/{token}/unlock",
            axum::routing::post(public_links::unlock),
        )
        // BI-19 part A (D5): make, change and end a dashboard's public link.
        // BI-19 part B1 (plan D10): who has what on a dashboard or folder.
        .route(
            "/api/dashboard/access",
            get(dashboard_access::get_access).put(dashboard_access::put_access),
        )
        .route(
            "/api/dashboard/access-preview",
            get(dashboard_access::access_preview),
        )
        // BI-19 part E (D15): comments. The router asks "signed in"; `view` on the
        // dashboard (and author or `manage` for delete) is checked in the handler.
        .route(
            "/api/dashboard/comments",
            get(dashboard_comments::list).post(dashboard_comments::post),
        )
        .route(
            "/api/dashboard/comments/people",
            get(dashboard_comments::people),
        )
        .route(
            "/api/dashboard/comments/mentions/read",
            axum::routing::post(dashboard_comments::mark_read),
        )
        .route(
            "/api/dashboard/comments/{id}",
            axum::routing::put(dashboard_comments::edit).delete(dashboard_comments::remove),
        )
        .route(
            "/api/dashboard/public-link",
            get(public_links::get_link)
                .put(public_links::put_link)
                .delete(public_links::delete_link),
        )
        // PR #246 review BLOCKER 1: a public link and an embed read a map's
        // boundary through their own token, the way they read the board's
        // data; the console's own route keeps the signed-in reader.
        .route(
            "/api/public/dashboard/{token}/maps/{id}/geojson",
            get(embed::public_map_geojson),
        )
        .route(
            "/api/embed/maps/{id}/geojson",
            axum::routing::post(embed::embed_map_geojson),
        )
        .route("/api/ai/chat", axum::routing::post(ai::chat))
        .route("/api/ai/tool", axum::routing::post(ai::tool_call))
        .route(
            "/api/ai/sessions",
            get(ai::sessions_get)
                .post(ai::sessions_save)
                .patch(ai::sessions_rename)
                .delete(ai::sessions_delete),
        )
        .route("/api/ai/build-status", get(ai::build_status))
        // The caller's own remembered words for the chat; see `routes::ai::terms`.
        .route(
            "/api/ai/terms",
            get(ai::terms::list_terms)
                .put(ai::terms::put_term)
                .delete(ai::terms::delete_term),
        )
        // WS5 item F1: navbar bell — real, honest open-alert/pending-approval
        // lists (never a fabricated `unreadCount`, never a zero that reads
        // as "genuinely nothing" without Postgres — see `routes::notifications`).
        .route("/api/notifications", get(notifications::list))
        // Per-user Home layout; see `routes::home`.
        .route(
            "/api/home/layout",
            get(home::get_layout)
                .put(home::put_layout)
                .delete(home::delete_layout),
        )
        // Deployment-wide report time zone and first day of the week
        // (`BI-9`); see `routes::settings`.
        .route(
            "/api/settings/reporting",
            get(settings::get_reporting).put(settings::put_reporting),
        )
        // The deployment's mail server, account and console address
        // (`ADM-7`); see `routes::settings`. Reading needs
        // `settings:write` like changing does (plan D4): a mail server's
        // name and account are not for every signed-in person.
        .route(
            "/api/settings/email",
            get(settings::get_email).put(settings::put_email),
        )
        // One test email to the caller's own address (`ADM-7` plan D10).
        .route(
            "/api/settings/email/test",
            axum::routing::post(settings::post_email_test),
        )
        // Which of the deployment's features are set up (`ADM-6`); see
        // `routes::settings`.
        .route("/api/settings/deployment", get(settings::get_deployment))
        // The deployment's sign-in limits (`ADM-8`): the failed-login
        // limit, the window, the lockout, the retention and the longest
        // life of a signed embed link. See `routes::settings`.
        .route(
            "/api/settings/sign-in",
            get(settings::get_sign_in).put(settings::put_sign_in),
        )
        // The workspace's name, logo, dark-mode logo and icon (`ADM-2`);
        // see `routes::settings`. Reading the admin view, saving the name,
        // removing a picture and resetting all need `settings:write`.
        .route(
            "/api/settings/general",
            get(settings::get_general)
                .put(settings::put_general)
                .delete(settings::delete_general),
        )
        // A picture arrives as a form, so this route alone takes a body of
        // 1 MiB (the 512 KB logo limit and the form's framing); the layer on
        // the `PUT` keeps the raised limit off every other route. The path
        // is the one constant `routes::picture_drain` reads too, so the
        // drain and the route cannot name different paths.
        .route(
            picture_drain::PICTURE_ROUTE_PATTERN,
            put(settings::put_general_image)
                .layer(DefaultBodyLimit::max(settings::PICTURE_BODY_LIMIT_BYTES))
                .delete(settings::delete_general_image),
        )
        // The two public routes of the same feature: the sign-in page asks for
        // the name and the pictures before any session exists (`policy.rs`
        // says why they are public).
        .route("/api/branding", get(settings::get_branding))
        .route(
            "/api/branding/images/{kind}",
            get(settings::get_branding_image),
        )
        // The deployment's assistant provider (`ADM-9`): the address, the
        // model and the key. See `routes::settings`.
        .route(
            "/api/settings/assistant",
            get(settings::get_assistant).put(settings::put_assistant),
        )
        // One minimal request to the assistant's provider, with the saved
        // values (`ADM-9`).
        .route(
            "/api/settings/assistant/test",
            axum::routing::post(settings::post_assistant_test),
        )
        // The deployment's SSO / OIDC settings (`ADM-12`). See `routes::settings`.
        .route(
            "/api/settings/sso",
            get(settings::get_sso).put(settings::put_sso),
        )
        .route(
            "/api/settings/sso/test",
            axum::routing::post(settings::post_sso_test),
        )
        .route("/api/settings/sso/test/{id}", get(settings::get_sso_test))
        // Time and row limits of charts and Query Studio (`BI-5`); see
        // `routes::query_limits`.
        // Stop (`BI-5`): ends the caller's own queries of one run.
        .route(
            "/api/query/cancel",
            axum::routing::post(query_cancel::cancel),
        )
        .route(
            "/api/settings/limits",
            get(query_limits::get_limits).put(query_limits::put_limits),
        )
        // Phase 2 identity domain.
        .merge(identity_routes::routes())
        // Phase 2, Task 2.7: connector definitions.
        .merge(connectors_routes::routes(&state))
        // ADR 0014: files uploaded from the console and loaded into raw
        // tables. Tenant-scoped like connectors.
        .merge(uploads_routes::routes(&state))
        .merge(maps_routes::routes())
        // Phase 2, Task 2.8: knowledge sources and vector jobs (metadata
        // only — no `search` route here, see `routes::knowledge`'s module
        // doc comment).
        .merge(knowledge_routes::routes())
        // Phase 2, Task 2.9 (WEB-4): the employee list/detail/run reads,
        // tools, run detail and approvals. Workflows, employee creation,
        // lifecycle changes and the runs list were retired.
        .merge(agents_routes::routes())
        // Task 3.2: login/logout/me/change-password.
        .merge(auth_routes::routes());

    gated(routes, state)
}

/// Puts `auth_gate` and the timeout around every registered route, and
/// answers what no route serves (QA `LH-BI-13-02`, `LH-BLD-2-03`,
/// `LH-DATA-14-04`, `LH-RPT-1-11`; `SEC-72`, decision `DEC-19`).
///
/// # Why the order of these seven calls is the fix
///
/// `.layer(auth_gate)` wraps every method handler of a path *and* the path's
/// own "no handler for this method" fallback, which is why a request for a
/// method no route has reached the gate and answered
/// `500 route_policy_unclassified` before this change. The two fallbacks
/// below are set **after** that layer, so they are not wrapped by it:
///
/// - a path that exists with no handler for the method answers 405 — nothing
///   runs, so nothing is opened;
/// - a path no route matches answers 404 — the gate's `MatchedPath` extractor
///   used to fail there, and axum answered `500 No matched path found`.
///
/// A handler still runs behind the gate: one missing from `POLICY_TABLE`
/// still answers `500 route_policy_unclassified` (principle 3, unchanged). A
/// path registered with `axum::routing::any` (the `Iceberg` door) has a
/// fallback of its own, which is not the default one, so it is not replaced
/// and stays behind the gate. Do not reorder these calls.
///
/// `GOV-1`: `audit_gate` sits between the query scope and `auth_gate`. It
/// needs the principal `auth_gate` puts in the request, so it must be inside
/// it; it writes the audit row of a `Central` route after the handler answers
/// (`crate::audit_coverage`), so it must wrap the handler, and a layer added
/// before it (the query scope) would run per query inside the handler's
/// response instead. Like the gate, it is added before the two fallbacks, so
/// a `404` or `405` writes nothing.
///
/// `ADM-5` (D11): `module_gate` sits inside `auth_gate` and outside
/// `audit_gate`, so an unauthenticated call still gets `401` first, a
/// switched-off route answers D3's fixed `404 module_disabled` before any
/// handler runs, and no audit row is invented for a module that does not
/// exist on this installation. `POLICY_TABLE` is untouched (the default
/// config maps every route to no module).
///
/// `ADM-2` (plan adm-120): the picture route's drain sits between the gate
/// and the fallbacks, so it wraps the gate but not the fallbacks. It is
/// outside `auth_gate` because the gate's `401` is one of the early answers
/// the drain exists for — an unauthenticated caller must get the JSON error
/// on a connection that is still usable, not a reset — and it is inside
/// `timeout_middleware` because the time it spends draining a body counts
/// against the request's deadline. `route_layer` (not `layer`) because it
/// must not touch the fallbacks: a `404` or `405` writes nothing and reads
/// nothing.
fn gated(routes: Router<AppState>, state: AppState) -> Router {
    routes
        // Task 3.2: the one authorization gate every route (bar the four
        // `Policy::Public` entries in `crate::policy::POLICY_TABLE`) passes
        // through, driven entirely by that table rather than per-handler
        // checks. Added before `timeout_middleware` (in `.layer()`'s
        // outermost-last ordering, this makes `timeout_middleware` the
        // OUTER layer) so a slow session/permission check while a caller
        // has the connection open still counts against the request's
        // deadline instead of running unbounded outside it.
        // `BI-5`: the run every query of this request belongs to. Inside
        // `auth_gate` so the principal it names is already there.
        .layer(from_fn_with_state(
            state.clone(),
            crate::query_limits::scope_middleware,
        ))
        // `GOV-1`: the central audit writer, inside `auth_gate` so the
        // principal is already in the request.
        .layer(from_fn_with_state(
            state.clone(),
            crate::audit_coverage::audit_gate,
        ))
        // `ADM-5` D11: switched-off modules answer D3's fixed 404 inside
        // `auth_gate` (so 401 still wins) and outside `audit_gate` (so a
        // switched-off route writes no audit row).
        .layer(from_fn_with_state(state.clone(), module_gate))
        .layer(from_fn_with_state(state.clone(), auth_gate))
        // `ADM-2` (plan adm-120): the picture route's drain, outside the
        // gate and inside the timeout. See `routes::picture_drain`.
        .route_layer(from_fn(picture_drain::drain))
        .method_not_allowed_fallback(method_not_allowed)
        .fallback(no_such_address)
        .layer(from_fn_with_state(state.clone(), timeout_middleware))
        .with_state(state)
}

/// The fixed D3 body of a switched-off route (`ADM-5`).
///
/// Field order is the contract's order: `error` first (`module_disabled`),
/// then `message` — the same sentence the assistant receives when it calls
/// a tool of a switched-off module.
#[derive(Debug, Serialize)]
struct ModuleDisabledBody {
    error: &'static str,
    message: &'static str,
}

/// Refuses every route of a switched-off module with D3's fixed `404`
/// (`ADM-5` D3/D11).
///
/// Runs inside `auth_gate` so an unauthenticated call is answered `401`
/// first; public routes of a switched-off module (the embed and public
/// dashboard routes) still reach this layer and answer `404`. The path is
/// the concrete request URI rather than the matched route pattern because
/// `/api/governance/{kind}` carries both gated and core kinds
/// (`crate::modules::module_for_path` documents the split).
async fn module_gate(State(state): State<AppState>, req: Request, next: Next) -> Response {
    if let Some(module) = crate::modules::module_for_path(req.uri().path())
        && state.config.is_module_disabled(module)
    {
        return (
            StatusCode::NOT_FOUND,
            ApiJson(ModuleDisabledBody {
                error: crate::modules::MODULE_DISABLED_ERROR,
                message: crate::modules::MODULE_DISABLED_MESSAGE,
            }),
        )
            .into_response();
    }
    next.run(req).await
}

/// The name `crate::audit_coverage::AUDIT_TABLE` gives `POST /api/ai/tool`,
/// and the action of the `refused` row `auth_gate` writes when it turns the
/// call away (`GOV-1`). The handler writes one row per tool call under the
/// tool's own name, through the assistant's own gate, so the table's name is
/// only the label of a refusal at the gate. It lives here, outside
/// `routes::ai`, because the table's guard test looks for each `Handler`
/// action as a literal in `src/routes/`, and the tool names that are already
/// literals there (`create_chart`) would make a refused call read as a
/// refused tool.
pub(crate) const ASSISTANT_TOOL_ACTION: &str = "assistant.tool";

/// The name `crate::audit_coverage::AUDIT_TABLE` gives `POST /api/ai/chat`;
/// see [`ASSISTANT_TOOL_ACTION`]. A chat turn writes its rows per tool call
/// under each tool's own name.
pub(crate) const ASSISTANT_CHAT_ACTION: &str = "assistant.chat";

/// The sentence a request for a method no route serves is told (`SEC-72`,
/// decision `DEC-19`; QA `LH-BI-13-02`, `LH-BLD-2-03`, `LH-DATA-14-04`,
/// `LH-RPT-1-11`). One sentence for every path, like every other error.
const METHOD_NOT_ALLOWED: &str = "This method is not allowed on this address.";

/// The sentence a request for an address no route matches is told
/// (`SEC-72`, decision `DEC-19`).
const NO_SUCH_ADDRESS: &str = "No such address.";

/// Answers 405 for a path that exists with no handler for the method asked
/// for (QA `LH-BI-13-02`, `LH-BLD-2-03`, `LH-DATA-14-04`, `LH-RPT-1-11`;
/// `SEC-72`, decision `DEC-19`).
///
/// It runs outside `auth_gate` on purpose: it serves nothing, so there is
/// nothing to authorize, and no request the gate would refuse is answered
/// any differently by it.
async fn method_not_allowed() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        ApiJson(FixedErrorBody {
            error: METHOD_NOT_ALLOWED.to_owned(),
        }),
    )
        .into_response()
}

/// Answers 404 for an address no route matches (QA `LH-BI-13-02`,
/// `LH-BLD-2-03`, `LH-DATA-14-04`, `LH-RPT-1-11`; `SEC-72`, decision
/// `DEC-19`).
///
/// It runs outside `auth_gate` on purpose: it serves nothing, so there is
/// nothing to authorize, and it says nothing about what exists.
async fn no_such_address() -> crate::error::ApiRejection {
    ApiError::NotFound(NO_SUCH_ADDRESS.to_owned()).into()
}

/// `GET /health` — liveness, plus whether the application database is
/// usable (`OPS-4` decision 2).
///
/// Answers `200` whenever this process can answer at all. With no usable
/// Postgres it still serves every Phase 1 route (catalog, overview, query,
/// storage), and the ops gates (`ops/g*/`) poll this endpoint for a `200`
/// to decide the API is up — a non-`200` would report the whole API as
/// down while most of it answers. The body carries the database's state
/// instead, so "up but degraded" is visible rather than a green check over
/// a schema the code cannot use.
///
/// `version` is this build's version (REL-2 decision D7): a console
/// compares it with its own version to say whether the two match.
async fn health(State(state): State<AppState>) -> ApiJson<HealthBody> {
    ApiJson(HealthBody {
        status: "ok",
        database: if state.database_ready() {
            "ok"
        } else {
            "unavailable"
        },
        version: crate::readiness::VERSION,
    })
}

/// [`health`]'s body. `status` is `ok` for any process that answers this
/// route; `database` is `ok` only once the start-up step confirmed the
/// schema is at this build's version (`crate::state::AppState::
/// database_ready`), and `unavailable` otherwise — no pool at all, an
/// unreachable one, or one that refused the migrations.
#[derive(Debug, Serialize)]
struct HealthBody {
    status: &'static str,
    database: &'static str,
    version: &'static str,
}

/// `GET /health/ready` — the readiness probe (REL-2 decision D7).
///
/// `200` when `Postgres` is at this build's schema version, `ClickHouse`
/// answers `SELECT 1` and the Iceberg REST catalog answers its config
/// request; `503` otherwise, with the SAME body shape so a caller learns
/// which dependency is not ready. Each check is only `"ok"` or
/// `"failed"` — no upstream text ever reaches this public route (AGENTS.md
/// rule 4).
///
/// This is a different question from [`health`], which stays a liveness
/// probe: an installer or an updater waits on THIS route, and the ops
/// gates keep polling `/health`.
///
/// The answer is reused for two seconds (REL-2 S1 review SHOULD-FIX 1):
/// this route is public, so a loop of anonymous requests must not turn
/// into a Postgres query, a `ClickHouse` query and a Lakekeeper call
/// each.
async fn ready(State(state): State<AppState>) -> Response {
    let body = crate::readiness::ready_body(&state).await;
    let status = if body.ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, ApiJson(body)).into_response()
}

/// The JSON body shape a fixed error response takes — same
/// `{"error": "<message>"}` envelope every other error response in this
/// crate uses (see [`crate::error::ApiRejection`]), rather than the bare,
/// content-type-less body `tower_http::timeout::TimeoutLayer` produces on
/// its own.
///
/// Two responses have no route of their own to render this through: the
/// request timeout ([`timeout_middleware`]) and the 405 for a method no
/// handler serves ([`method_not_allowed`]). The picture route's drain
/// (`routes::picture_drain`) renders its 413 through it as well.
///
/// `pub(crate)`, not private: the drain is a sibling module and needs the
/// same envelope for its own answer.
#[derive(Debug, Serialize)]
pub(crate) struct FixedErrorBody {
    error: String,
}

/// Wraps every route in a per-route deadline (see [`route_timeout`]),
/// matching each TypeScript route handler's `export const maxDuration`.
/// Unlike `tower_http::timeout::TimeoutLayer::with_status_code`, which
/// returns an empty, content-type-less body on expiry — the one response
/// path that violated the `{"error": "<message>"}` /
/// `application/json;charset=utf-8` contract every other response honors —
/// this renders the same JSON error envelope via [`ApiJson`].
async fn timeout_middleware(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let path = req.uri().path();
    // Only a route that runs queries under the limits reads them (BI-5 plan
    // D4); every other route keeps its fixed deadline without a settings read.
    let longest = if limit_bearing(path) {
        crate::query_limits::snapshot(&state)
            .await
            .ok()
            .map(|snap| snap.longest_timeout())
    } else {
        None
    };
    let timeout = deadline_for(path, longest);
    match tokio::time::timeout(timeout, next.run(req)).await {
        Ok(response) => response,
        Err(_elapsed) => (
            StatusCode::REQUEST_TIMEOUT,
            ApiJson(FixedErrorBody {
                error: "request timeout".to_owned(),
            }),
        )
            .into_response(),
    }
}

/// Every AI tool permission — `routes::ai::registry::TOOLS`'s non-empty
/// `permission` fields (`WEB-8` D5). A `pub` fn on this module because
/// `registry` itself is only `pub(in crate::routes)`: the permission
/// catalog's drift test (`tests/permission_catalog.rs`) reads the tool
/// permissions through this, so `PERMISSIONS` cannot fall behind what
/// the tools gate.
pub fn ai_tool_permissions() -> impl Iterator<Item = &'static str> {
    ai::registry::TOOLS
        .iter()
        .map(|tool| tool.permission)
        .filter(|permission| !permission.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// D2 regression: the timeout was a uniform 60s across every route,
    /// but the TypeScript declares a longer `maxDuration` for `ai/chat`
    /// (120s, an 8-round LLM tool loop) — a blanket 60s bound 408'd a
    /// legitimate in-flight request. Pins the per-route table to the TS
    /// `export const maxDuration` grep.
    /// `BI-1` review fix (BLOCKER) R2: the downloads keep the budgets they were
    /// built for. The console proxy (`next.config.ts` `proxyTimeout`) must be at
    /// least the largest of these.
    #[test]
    fn the_download_routes_have_their_own_timeouts() {
        assert_eq!(
            route_timeout("/api/dashboard/chart-export"),
            Duration::from_secs(310)
        );
        assert_eq!(
            route_timeout("/api/dashboard/table-export"),
            Duration::from_secs(310)
        );
        assert_eq!(
            route_timeout("/api/dashboard/export/pdf"),
            Duration::from_secs(140)
        );
        assert!(Duration::from_secs(310) > crate::export::EXPORT_TIMEOUT);
        assert!(PDF_REQUEST_TIMEOUT > crate::pdf::PDF_SLOT_WAIT + crate::pdf::PDF_DEADLINE);
        // Everything else keeps the default.
        assert_eq!(
            route_timeout("/api/dashboard/export"),
            DEFAULT_REQUEST_TIMEOUT
        );
    }

    /// `QS-2`: a download of a whole result writes a file that can be
    /// gigabytes, so it gets the same outer bound as a board. The run route
    /// itself keeps the default, and a path that has nothing to do with a
    /// download keeps it too.
    #[test]
    fn a_result_download_gets_the_board_outer_bound() {
        assert_eq!(
            route_timeout("/api/query/run/q-1750000000/download"),
            crate::query_limits::BOARD_DEADLINE_CAP
        );
        assert_eq!(route_timeout("/api/query/run"), DEFAULT_REQUEST_TIMEOUT);
        assert_eq!(route_timeout("/api/catalog"), DEFAULT_REQUEST_TIMEOUT);
    }

    /// The sentence a query string the route cannot read is told is written
    /// down once in the crate (`QS-2`): one constant, so the routes that
    /// answer with it cannot drift apart. The scan counts the quoted
    /// sentence over the crate's own sources, so a second copy of it fails
    /// this test.
    #[test]
    fn the_unreadable_query_string_is_written_down_once() -> std::io::Result<()> {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        rust_files(&root, &mut files)?;
        // The quoted sentence, so a prose mention of it in a doc comment is
        // not counted: only a copy of the words themselves is.
        let quoted = format!("{QUERY_STRING_UNREADABLE:?}");
        let mut found: Vec<(String, usize)> = Vec::new();
        for path in &files {
            let text = std::fs::read_to_string(path)?;
            let count = text.matches(&quoted).count();
            if count > 0 {
                let name = path
                    .strip_prefix(&root)
                    .unwrap_or(path.as_path())
                    .display()
                    .to_string();
                found.push((name, count));
            }
        }
        assert_eq!(
            found,
            vec![("routes/mod.rs".to_owned(), 1)],
            "the sentence must be written down once, in routes/mod.rs"
        );
        Ok(())
    }

    /// Every `.rs` file under `dir`, recursively.
    fn rust_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) -> std::io::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            if path.is_dir() {
                rust_files(&path, out)?;
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
        Ok(())
    }

    /// `BI-5` plan D4: the query route follows the longest configured limit
    /// plus 15 s, a board route gets the outer cap, everything else keeps its
    /// fixed deadline, and an unreadable setting keeps the fixed one too.
    #[test]
    fn limit_bearing_routes_follow_the_longest_configured_limit() {
        let longest = Some(Duration::from_secs(300));
        assert_eq!(
            deadline_for("/api/query/run", longest),
            Duration::from_secs(315)
        );
        // BI-45: the console's save and both previews wait for the limit.
        for path in ["/api/dashboard/specs", "/api/dashboard/specs/preview"] {
            assert_eq!(
                deadline_for(path, longest),
                Duration::from_secs(315),
                "{path}"
            );
            assert_eq!(deadline_for(path, None), route_timeout(path), "{path}");
        }
        // BI-45 review round 1 R3: the assistant's confirmed save runs here,
        // so it waits on its statement's limit too.
        assert_eq!(
            deadline_for("/api/ai/tool", longest),
            Duration::from_secs(315)
        );
        assert_eq!(
            deadline_for("/api/ai/tool", None),
            route_timeout("/api/ai/tool")
        );
        // Twice the limit: the source preview runs its source again for the
        // chart.
        assert_eq!(
            deadline_for("/api/dashboard/sources/preview", longest),
            Duration::from_secs(615)
        );
        assert_eq!(
            deadline_for("/api/dashboard/sources/preview", None),
            route_timeout("/api/dashboard/sources/preview")
        );
        for board in [
            "/api/dashboard",
            "/api/render/data",
            "/api/embed/data",
            "/api/public/dashboard/abc",
        ] {
            assert_eq!(
                deadline_for(board, longest),
                crate::query_limits::BOARD_DEADLINE_CAP,
                "{board}"
            );
            assert_eq!(deadline_for(board, None), route_timeout(board), "{board}");
        }
        // BI-5 review S1: routes under the board prefixes that run no tile.
        for other in [
            "/api/dashboard/export",
            "/api/catalog",
            "/api/ai/chat",
            "/api/embed/frame",
            "/api/embed/values",
            "/api/public/dashboard/abc/unlock",
            "/api/public/dashboard/",
        ] {
            assert_eq!(
                deadline_for(other, longest),
                route_timeout(other),
                "{other}"
            );
            assert!(!limit_bearing(other));
        }
    }

    #[test]
    fn chat_timeout_defaults_to_120s_and_clamps_an_operator_override() {
        assert_eq!(chat_timeout_from(None), Duration::from_secs(120));
        assert_eq!(chat_timeout_from(Some("")), Duration::from_secs(120));
        assert_eq!(chat_timeout_from(Some("abc")), Duration::from_secs(120));
        assert_eq!(chat_timeout_from(Some("600")), Duration::from_secs(600));
        assert_eq!(chat_timeout_from(Some("5")), Duration::from_secs(30));
        assert_eq!(chat_timeout_from(Some("99999")), Duration::from_mins(30));
    }

    #[test]
    fn route_timeout_matches_typescript_max_duration() {
        assert_eq!(route_timeout("/api/ai/chat"), Duration::from_secs(120));
        assert_eq!(
            route_timeout("/api/query/run"),
            DEFAULT_REQUEST_TIMEOUT,
            "TS declares maxDuration = 60, same as the default"
        );
        assert_eq!(
            route_timeout("/api/dashboard/export"),
            DEFAULT_REQUEST_TIMEOUT,
            "no TS maxDuration export — falls back to the default"
        );
        assert_eq!(DEFAULT_REQUEST_TIMEOUT, Duration::from_secs(60));
        // RPT-1: "Send now" makes the files in the request.
        assert_eq!(
            route_timeout("/api/reports/subscriptions/0b7e/send"),
            EXPORT_REQUEST_TIMEOUT
        );
        assert_eq!(
            route_timeout("/api/reports/subscriptions/0b7e"),
            DEFAULT_REQUEST_TIMEOUT
        );
        // BI-19 D review SF-D6: an import runs up to 200 charts; its preview is
        // one schema read per table and keeps the default.
        assert_eq!(
            route_timeout("/api/dashboard/import"),
            EXPORT_REQUEST_TIMEOUT
        );
        assert_eq!(
            route_timeout("/api/dashboard/import/preview"),
            DEFAULT_REQUEST_TIMEOUT
        );
    }

    /// `SRC-13` decision D9: the discovery routes carry a listing call of up to
    /// 120 s, so they get 130 s, and only they do.
    #[test]
    fn the_discovery_routes_take_130_seconds_and_nothing_else_under_connectors_does() {
        for path in [
            "/api/connectors/conn-1/discovery/list",
            "/api/connectors/conn-1/discovery/preview",
        ] {
            assert_eq!(route_timeout(path), Duration::from_secs(130), "{path}");
        }
        for path in [
            "/api/connectors/conn-1",
            "/api/connectors/conn-1/test",
            "/api/connectors/conn-1/discovery/other",
            "/api/connectors//discovery/list",
            "/api/connectors/discovery/list",
            "/api/other/conn-1/discovery/list",
        ] {
            assert_eq!(route_timeout(path), DEFAULT_REQUEST_TIMEOUT, "{path}");
        }
    }

    /// `POST /api/uploads` receives up to 50 MB: it gets the longer bound
    /// (300 s), and only on its own path. `GET /api/uploads` shares that path
    /// by necessity; the per-upload routes, whose handlers only read a row or
    /// start a job, keep the default.
    #[test]
    fn the_upload_route_takes_five_minutes_and_the_per_upload_routes_the_default() {
        assert_eq!(route_timeout("/api/uploads"), Duration::from_secs(300));
        assert_eq!(UPLOAD_REQUEST_TIMEOUT, Duration::from_secs(300));
        for per_upload in [
            "/api/uploads/up-1",
            "/api/uploads/up-1/preview",
            "/api/uploads/up-1/ingest",
            "/api/uploads/",
            "/api/uploads/x/y",
            "/api/uploads/up-1/parts",
            "/api/uploads/up-1/complete",
            "/api/uploads/sessions",
            "/api/uploads/up-1/parts/",
            "/api/uploads//parts/1",
            "/api/uploads/up-1/parts/1/x",
        ] {
            assert_eq!(
                route_timeout(per_upload),
                DEFAULT_REQUEST_TIMEOUT,
                "{per_upload}"
            );
        }
    }

    /// `DATA-17`: one 8 MiB piece of a chunked upload gets the long bound, as
    /// the single request it replaces did.
    #[test]
    fn a_piece_of_a_chunked_upload_takes_five_minutes() {
        for piece in ["/api/uploads/up-1/parts/1", "/api/uploads/up-1/parts/256"] {
            assert_eq!(route_timeout(piece), UPLOAD_REQUEST_TIMEOUT, "{piece}");
        }
    }
}

/// Task 3.2's completeness regression: every route this crate mounts must
/// have gone through `crate::policy::auth_gate` and come out the other
/// side either genuinely public or genuinely gated — never silently open
/// because nobody remembered to add a `crate::policy::POLICY_TABLE` entry.
///
/// # Why this is a live-router test, not just a `policy.rs` unit test
///
/// `crate::policy`'s own unit tests already pin down `policy_for`'s
/// lookup logic in isolation. What THIS module proves is the wiring: that
/// the middleware is actually layered onto `router()`, that
/// `MatchedPath` really does resolve to the same pattern strings written
/// in `POLICY_TABLE`, and that the deny-by-default path
/// (`route_policy_unclassified`, 500) is reachable at all — none of which
/// a table-only unit test can catch if, say, a future refactor moved
/// `.layer(from_fn_with_state(state.clone(), auth_gate))` off the router
/// by accident.
///
/// # The RED demonstration (not committed — see the task's final report)
///
/// Temporarily adding a route to `router()` (e.g.
/// `.route("/api/__throwaway", get(health))`) with NO matching
/// `POLICY_TABLE` entry and running this suite turns
/// `every_policy_table_entry_is_mounted_and_gated_as_declared` from green
/// to failing on `entries_not_reachable`... no — it does not touch this
/// test (which only walks entries that already exist in the table); the
/// route that actually goes RED is a direct request to the throwaway path
/// itself, which this module also exercises through
/// `a_handler_that_is_not_in_the_policy_table_answers_500_and_is_never_served`,
/// asserting exactly the 500 `route_policy_unclassified` body deny-by-default
/// produces for a handler with no entry — a throwaway route hits that same
/// code path the moment it's requested, with no separate wiring needed to
/// prove it.
///
/// # What an unclassified request is NOT
///
/// `SEC-72` (decision `DEC-19`) split this apart: only a handler that exists
/// and has no entry answers this 500. A method no path's handler serves
/// answers 405, and an address no route matches answers 404 — neither
/// reaches `auth_gate`, so neither is a policy question at all.
/// `HEAD` on a path that serves `GET` still answers 500 (`DEC-19` D8): axum
/// answers `HEAD` with the `GET` handler, so a handler exists and
/// `("HEAD", path)` is not in the table.
#[cfg(test)]
mod route_policy_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use axum::Router;
    use axum::body::to_bytes;
    use axum::http::{Request, StatusCode};
    use axum::routing::get;
    use tower::ServiceExt;

    use crate::config::Config;
    use crate::policy::{ANY_METHOD, POLICY_TABLE, Policy};
    use crate::state::AppState;

    /// A router whose state can AUTHENTICATE, with nothing to connect to.
    ///
    /// `SEC-37`: an unset `DATABASE_URL` now means "no Postgres pool", and
    /// without one [`crate::auth::AuthenticatedPrincipal`] refuses every
    /// protected route with 503 before it looks at the request — the honest
    /// answer for a deployment that cannot check a credential, but it hides
    /// the 401 this test exists to observe (a `RequiresAuth` entry with no
    /// credential presented). So the state is built the way the old default
    /// DSN built it: a LAZY pool (`connect_lazy` does no I/O) at a
    /// throwaway address this test never dials, since the no-credential
    /// path never reaches it.
    fn test_router() -> axum::Router {
        super::router(test_state())
    }

    /// The state [`test_router`] builds, for a test that assembles a router
    /// of its own through [`super::gated`].
    ///
    /// PR #528 CI: the pool gets a short acquire timeout. A limit-bearing path
    /// (`limit_bearing`: the board routes, `/api/query/run`, the chart saves)
    /// makes [`super::timeout_middleware`] read the query limits before the
    /// auth gate answers 401, and that read dials this address. Nothing listens
    /// there, and sqlx retries a refused connection until the pool's acquire
    /// timeout, 30 seconds by default, so each such entry of the table cost
    /// 30 seconds: on `main` the sweep took 554 of its 600 seconds under
    /// nextest, and the three report entries of `BI-18` part D
    /// (`GET`/`PUT`/`DELETE /api/dashboard/reports/{id}`) pushed it past the
    /// limit. With 200 ms the same read fails just as it did, only at once;
    /// what the test asserts (the route is mounted and gated) is unchanged.
    fn test_state() -> AppState {
        const URL: &str = "postgres://test:test@127.0.0.1:5432/test";
        let env = std::collections::HashMap::from([("DATABASE_URL".to_owned(), URL.to_owned())]);
        let cfg = Config::from_map(&env).unwrap();
        let mut state = AppState::new(cfg);
        state.pg = Some(std::sync::Arc::new(
            sqlx::postgres::PgPoolOptions::new()
                .acquire_timeout(std::time::Duration::from_millis(200))
                .connect_lazy(URL)
                .unwrap(),
        ));
        state
    }

    /// `{id}`/`{token}`/`{kind}`/`{runId}` — any `{...}` capture segment —
    /// substituted with a fixed placeholder so the concrete request
    /// resolves to the exact route pattern the table names. axum matches
    /// by segment shape, not by the parameter's name, so which literal
    /// placeholder is used doesn't matter.
    fn concretize(pattern: &str) -> String {
        let mut out = String::with_capacity(pattern.len());
        let mut in_capture = false;
        for ch in pattern.chars() {
            match ch {
                '{' => in_capture = true,
                '}' => {
                    in_capture = false;
                    out.push('x');
                }
                _ if in_capture => {}
                _ => out.push(ch),
            }
        }
        out
    }

    async fn request(
        app: axum::Router,
        method: &str,
        path: &str,
    ) -> axum::http::Response<axum::body::Body> {
        app.oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
    }

    /// Every `POLICY_TABLE` entry resolves to a MOUNTED route (never 404 —
    /// a 404 here would mean the table has drifted from `router()`, the
    /// exact drift this whole module exists to catch), and is gated as
    /// declared with no credentials presented: `Policy::Public` never
    /// yields 401/403 for that reason, `Policy::RequiresAuth` and
    /// `Policy::RequiresPermission` both yield exactly 401 (no cookie, no
    /// bearer header presented at all — extraction fails before any
    /// permission check runs, so both policy kinds converge on 401 here,
    /// not 403; the 403 path is exercised separately in `tests/route_auth.rs`
    /// with a real, under-permissioned principal against live Postgres).
    #[tokio::test]
    async fn every_policy_table_entry_is_mounted_and_gated_as_declared() {
        let mut failures = Vec::new();
        for (method, pattern, policy) in POLICY_TABLE {
            // A `*` method entry (DATA-5's door, see `policy::ANY_METHOD`)
            // is probed with a method the route does NOT serve, so the
            // probe exercises the wildcard entry itself rather than the
            // exact entry beside it.
            let probe = if *method == ANY_METHOD {
                "POST"
            } else {
                *method
            };
            let path = concretize(pattern);
            let resp = request(test_router(), probe, &path).await;
            let status = resp.status();
            if status == StatusCode::NOT_FOUND {
                failures.push(format!(
                    "{method} {pattern} ({path}): table entry does not resolve to a mounted route (404) — table has drifted from routes::router"
                ));
                continue;
            }
            match policy {
                Policy::Public => {
                    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
                        failures.push(format!(
                            "{method} {pattern}: declared Public but got {status} with no credentials"
                        ));
                    }
                }
                Policy::RequiresAuth
                | Policy::RequiresPermission(_)
                | Policy::RequiresAnyPermission(_) => {
                    if status != StatusCode::UNAUTHORIZED {
                        failures.push(format!(
                            "{method} {pattern}: declared {policy:?} but got {status} (expected 401) with no credentials"
                        ));
                    }
                }
            }
        }
        assert!(failures.is_empty(), "\n{}", failures.join("\n"));
    }

    /// The deny-by-default regression itself: a handler with NO
    /// `POLICY_TABLE` entry is refused (500, `route_policy_unclassified`)
    /// rather than silently served.
    ///
    /// This used to prove the same property with `DELETE /health`, a method
    /// no handler serves. `DEC-19` (`SEC-72`) turns that request into a 405
    /// before the gate, which is the answer it should always have been, so
    /// the proof now needs a real handler: `GET` on a path nobody
    /// classified. The throwaway path deliberately does not start with
    /// `/api/`, so `every_registered_route_has_a_policy_entry`
    /// (`tests/route_auth.rs`) — which reads this file's `.route(` calls —
    /// does not report it, and it is the last `.route` of that chain.
    #[tokio::test]
    async fn a_handler_that_is_not_in_the_policy_table_answers_500_and_is_never_served() {
        let app = super::gated(
            Router::new()
                .route("/health", get(super::health))
                .route("/__sec72_unclassified", get(super::health)),
            test_state(),
        );
        let resp = request(app, "GET", "/__sec72_unclassified").await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            text.contains("route_policy_unclassified"),
            "expected the deny-by-default body, got: {text}"
        );
    }

    /// QA `LH-BI-13-02`, `LH-BLD-2-03`, `LH-DATA-14-04`, `LH-RPT-1-11`;
    /// `SEC-72` decision `DEC-19`: a path that exists with no handler for
    /// the method asked for answers 405 with one fixed sentence, with no
    /// credentials and never a 500.
    #[tokio::test]
    async fn a_method_no_handler_serves_answers_405_with_the_fixed_sentence() {
        let expected =
            serde_json::json!({ "error": "This method is not allowed on this address." });
        for (method, path) in [
            ("DELETE", "/health"),
            ("POST", "/api/dashboard"),
            ("GET", "/api/pipelines/x/target-lag"),
            ("DELETE", "/api/pipelines/x/target-lag"),
            ("POST", "/api/governance/quality/incidents"),
            ("PATCH", "/api/reports/subscriptions/x"),
        ] {
            let resp = request(test_router(), method, path).await;
            assert_eq!(
                resp.status(),
                StatusCode::METHOD_NOT_ALLOWED,
                "{method} {path} has no handler"
            );
            let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body, expected, "{method} {path}");
        }
    }

    /// QA `LH-BI-13-02`, `LH-BLD-2-03`, `LH-DATA-14-04`, `LH-RPT-1-11`;
    /// `SEC-72` decision `DEC-19`: an address no route matches answers 404
    /// with one fixed sentence. These three used to answer
    /// `500 No matched path found`, because `auth_gate`'s `MatchedPath`
    /// extractor failed before the router could say "no such address".
    #[tokio::test]
    async fn an_address_no_route_matches_answers_404_with_the_fixed_sentence() {
        let expected = serde_json::json!({ "error": "No such address." });
        for (method, path) in [
            ("GET", "/api/never-existed"),
            ("PATCH", "/api/governance/quality/incidents/x"),
            ("PUT", "/api/governance/quality/incidents/x"),
        ] {
            let resp = request(test_router(), method, path).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{method} {path}");
            let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body, expected, "{method} {path}");
        }
    }

    /// `SEC-72` decision `DEC-19`: a path registered with
    /// `axum::routing::any` (the `Iceberg` door) has its own fallback, which
    /// is not the default one, so [`super::gated`] does not replace it. It
    /// stays behind the gate: no credentials is 401, never a 405 that would
    /// have reached it before the gate.
    #[tokio::test]
    async fn a_route_registered_for_any_method_stays_behind_the_gate() {
        let resp = request(test_router(), "POST", "/api/iceberg/v1/config").await;
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "an any() route keeps its own gated fallback"
        );
    }
}
