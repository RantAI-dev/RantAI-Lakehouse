//! `GET/POST/PUT/DELETE /api/dashboard`, `/specs`, `/boards`, `/fields`,
//! `/records`, `/values`, `/export`, `/embed-info` — the BI dashboard
//! surface.
//!
//! Ports `src/app/api/dashboard/route.ts` and its seven sibling route files
//! under `src/app/api/dashboard/`. The heavy lifting (spec storage, board
//! CRUD, filtered `SQL` assembly) already lives in `lakehouse_bi::store` and
//! `lakehouse_bi::builder`; these handlers are thin HTTP wiring around that
//! crate, matching each TypeScript handler's status codes and JSON/error
//! shapes.

use std::collections::{BTreeMap, HashMap, HashSet};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use lakehouse_auth::Principal;
use lakehouse_bi::access::{Level, Viewer};
use lakehouse_bi::builder::{ReadContext, RelationColumns};
use lakehouse_bi::filters::{ColumnKind, validate_filters, without_inert};
use lakehouse_bi::grain::{Grain, TimeContext};
use lakehouse_bi::specs::{CHARTS, ChartKind, ChartSource, KPIS, to_render_spec};
use lakehouse_bi::store::{self, ChartInput, FilterDef, LayoutMap, StoredChartSpec};
use lakehouse_clickhouse::ChClient;
use lakehouse_core::ApiError;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::error::ApiResult;
use crate::json::ApiJson;
use crate::policy_engine::PolicyEngineObligations;
use crate::routes::dashboard_access::{require_entitled, viewer_for};
use crate::routes::dashboard_organise::{
    BOARD_NOT_FOUND, drop_tile, place_new_chart, require_board, require_chart_board,
    require_editable_chart, snapshot, snapshot_as, visible_live_chart_board,
};
use crate::routes::support::{
    effective_chart, is_numeric_type, mart_columns, render_stored_spec, run_chart_spec_sql,
    run_spec_sql, sources_for, stored_chart_sql, strip_non_ident,
};
use crate::sql_guard::check_sql_source;
use crate::state::AppState;
use crate::upstream_error;

// ── GET /api/dashboard ──────────────────────────────────────────────────

/// Query parameters accepted by `GET /api/dashboard`.
#[derive(Debug, Default, Deserialize)]
pub struct DashboardQuery {
    #[serde(default)]
    board: Option<String>,
    #[serde(default)]
    year: Option<String>,
    #[serde(default)]
    filters: Option<String>,
    /// BI-9: replaces the grain of every chart whose own grain is a
    /// truncation (`minute` to `year`). Absent: the board's saved grain, or
    /// each chart's own.
    #[serde(default)]
    grain: Option<String>,
    /// BI-11: `params=<JSON object, parameter name to value>`. A parameter
    /// not named here takes the board's saved value, else its default.
    #[serde(default)]
    params: Option<String>,
    /// BI-4 part B (feature decision 6): `fresh=1` computes every tile and
    /// replaces what was remembered; `fresh=<chart id>[,<chart id>]` does so
    /// for those charts only ("Refresh this tile"). Not read from an embed or
    /// a public link: a reader with no sign-in cannot force the engine to
    /// recompute a board.
    #[serde(default)]
    fresh: Option<String>,
    /// `BI-39` D7: read only chart `id` of the board — no built-in tile, no
    /// other stored chart. `serde(skip)` is the point: no request can narrow a
    /// dashboard read this way, only a caller inside this crate that decides
    /// from one tile (a chart alert's check, the PDF's chart image).
    #[serde(skip)]
    only: Option<String>,
    /// `BI-52` (plan D23): whether a parameter value that does not fit refuses
    /// the whole read. `serde(skip)` for the same reason as `only`: no request
    /// can set it. A read that produces a document (the PDF's print view) or
    /// decides something from the numbers sets it, and then a refused value is
    /// a 400 as it always was; the dashboard page's own read leaves it false
    /// and gets the refusal listed instead.
    #[serde(skip)]
    strict_params: bool,
}

impl DashboardQuery {
    /// The query the PDF's print view reads a board with (`BI-1` D3): the
    /// board and the filter, parameter and grain text the person had on screen.
    pub(crate) fn for_render(
        board: &str,
        filters: Option<&str>,
        params: Option<&str>,
        grain: Option<&str>,
    ) -> Self {
        Self {
            board: Some(board.to_owned()),
            year: None,
            filters: filters.map(str::to_owned),
            grain: grain.map(str::to_owned),
            params: params.map(str::to_owned),
            fresh: None,
            only: None,
            strict_params: true,
        }
    }

    /// The query one chart block of a report reads its chart with (`BI-18`
    /// part D, R1): the chart's dashboard with its saved filters, parameters
    /// and grain, and only that chart ([`Self::only_chart`]). Not strict: a
    /// saved parameter value that no longer fits is that tile's sentence, as on
    /// the dashboard page.
    pub(crate) fn for_report(board: &str, chart: &str) -> Self {
        Self {
            board: Some(board.to_owned()),
            ..Self::default()
        }
        .only_chart(chart)
    }

    /// The same read with every tile computed and its entry replaced
    /// (`fresh=1`). For a caller that decides something from the numbers *now*
    /// (the report runner's "skip when empty"): a remembered answer within the
    /// install's rule is fine to show, not to base a send/skip on (RPT-1 skip
    /// when empty, PR #245 CI).
    #[must_use]
    pub(crate) fn fresh_all(mut self) -> Self {
        self.fresh = Some("1".to_owned());
        self
    }

    /// The same read with only chart `id` computed fresh (`fresh=<id>`), the
    /// other tiles of the board staying as remembered. For a caller that
    /// decides from one tile's number *now* (a chart alert's crossing and
    /// recovery, `BI-19` C, PR #250 CI): a remembered number would delay a
    /// recovery by the cache's age, and computing the whole board every
    /// check would cost far more than the one tile the rule watches.
    #[must_use]
    pub(crate) fn fresh_chart(mut self, id: &str) -> Self {
        self.fresh = Some(id.to_owned());
        self
    }

    /// The same read with only chart `id`: `get_body` adds no built-in tile and
    /// keeps of the board's stored charts only that one (`BI-39` D7). For a
    /// caller that decides from a single tile — a chart alert's check, the
    /// PDF's chart image — so a board of twelve charts runs one statement, not
    /// twelve. Everything else (filters, tabs, parameters, grain, masks, and
    /// the 404 for a board the person cannot see) is unchanged.
    #[must_use]
    pub(crate) fn only_chart(mut self, id: &str) -> Self {
        self.only = Some(id.to_owned());
        self
    }
}

/// Why [`get_body`] stopped: the store failed, or the request's parameter
/// values were refused (a 400 before any tile is read).
#[derive(Debug)]
enum BodyError {
    Store(lakehouse_clickhouse::ChError),
    Params(ApiError),
    /// The dashboard asked for is not one the caller may see (`BI-19` part B1):
    /// unknown, in the trash, private to somebody else, or outside what their
    /// rules give. One answer for all, so an id guess learns nothing.
    NotFound,
}

impl From<lakehouse_clickhouse::ChError> for BodyError {
    fn from(err: lakehouse_clickhouse::ChError) -> Self {
        Self::Store(err)
    }
}

/// What the caller asked of the dashboard's grain switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum GrainRequest {
    /// No `grain` parameter: the board's saved grain applies, if any.
    #[default]
    Saved,
    /// `grain=own`: each chart keeps its own grain, saved default or not.
    Own,
    /// One of the truncations.
    Switch(Grain),
}

impl From<Option<Grain>> for GrainRequest {
    fn from(g: Option<Grain>) -> Self {
        g.map_or(Self::Saved, Self::Switch)
    }
}

/// The `grain` query of `GET /api/dashboard`: absent or blank, `own`, or a
/// truncation.
///
/// # Errors
///
/// 400 with our message for any other text, a part of the date included.
fn parse_grain_request(raw: Option<&str>) -> Result<GrainRequest, ApiError> {
    if raw.map(str::trim) == Some("own") {
        return Ok(GrainRequest::Own);
    }
    parse_grain_param(raw).map(GrainRequest::from)
}

/// A `grain` query value as a dashboard switch: one of the truncations.
///
/// # Errors
///
/// 400 with our message for any other text, a part of the date included (a
/// part cannot replace every chart's grain).
fn parse_grain_param(raw: Option<&str>) -> Result<Option<Grain>, ApiError> {
    let Some(raw) = raw.map(str::trim).filter(|r| !r.is_empty()) else {
        return Ok(None);
    };
    Grain::parse(raw)
        .filter(|g| g.is_truncation())
        .map(Some)
        .ok_or_else(|| {
            ApiError::BadRequest(
                "grain must be one of minute, hour, day, week, month, quarter, year.".to_owned(),
            )
        })
}

/// `GET /api/dashboard` — the combined tile data + metadata payload the
/// main dashboard view renders.
///
/// WS7 item D1: `Policy::RequiresPermission("dashboard:read")` (see
/// `policy.rs`) guarantees a real `Extension<Principal>` is always
/// present here — its `role_names`/id/tenant ids are threaded into every
/// tile's `run_spec_sql` call, so a masking/row-filter policy applies to
/// the authenticated dashboard viewer, exactly as it would in Query
/// Studio.
pub async fn get(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Query(q): Query<DashboardQuery>,
    headers: HeaderMap,
) -> Response {
    match payload_for(&state, &principal, &q, &headers).await {
        Ok(body) => (StatusCode::OK, ApiJson(body)).into_response(),
        Err(response) => response,
    }
}

/// Whether the deployment can make a PDF: a Gotenberg to ask, an address the
/// renderer reaches the console at, and the secret the render token is signed
/// with (`RENDER_TOKEN_SECRET`, its own server-only secret, BI-1 review fix
/// (BLOCKER) R1). Any one missing is "not set up" (`BI-1`, feature decision 6).
pub(crate) fn pdf_supported(config: &crate::config::Config) -> bool {
    config.gotenberg_url.is_some()
        && config.console_internal_url.is_some()
        && config.render_token_secret.is_some()
}

/// The payload `GET /api/dashboard` answers for `principal`: the board's
/// tiles read as that person (masks, row filters), the formatting settings and
/// whether the person may download. The one copy, called by the route and by
/// the PDF's print view (`routes::render`, `BI-1` D3) so the file shows what
/// the screen shows.
///
/// # Errors
///
/// The response to send instead: 400 for filters or grain that do not fit,
/// and for a parameter value that does not fit when the read is strict
/// (`BI-52`, `q.strict_params`); a fixed sentence for a store failure.
#[allow(
    clippy::result_large_err,
    reason = "the Err is a ready Response the caller returns verbatim; boxing it would change every call site for no gain on the success path (REL-9 decision D2, PR #204 CI)"
)]
pub(crate) async fn payload_for(
    state: &AppState,
    principal: &Principal,
    q: &DashboardQuery,
    headers: &HeaderMap,
) -> Result<Value, Response> {
    let placeholders = crate::sql_rewrite::PlaceholderValues {
        principal_id: Some(principal.id.uuid().to_string()),
        principal_tenant_ids: principal
            .tenant_ids
            .iter()
            .map(ToString::to_string)
            .collect(),
    };
    let reject = |err: ApiError| crate::error::ApiRejection(err).into_response();
    // BI-18 part C, part 2: a board in the trash or in somebody else's
    // personal space reads as a board that does not exist. BI-19 part B1: so
    // does one the caller's rules leave out, and the caller who holds no
    // `dashboard:read` and no rule is refused here (the router floor is "signed
    // in", plan D8).
    // BI-19 B2 review note: one resolution serves the read and the level.
    let scope = crate::routes::dashboard_access::payload_scope(state, principal)
        .await
        .map_err(reject)?;
    let viewer = scope.viewer.clone();
    // BI-18: a malformed `filters` used to be ignored without a word, which
    // showed an unfiltered dashboard for a filter the caller believed was on.
    let param_filters = parse_filters_param(q.filters.as_deref()).map_err(reject)?;
    let requested = parse_grain_request(q.grain.as_deref()).map_err(reject)?;
    let time = crate::routes::settings::time_context(state)
        .await
        .map_err(reject)?;
    // BI-17 part A: the number locale, company palette and fonts go out in the
    // payload's `reporting` object next to the zone.
    let format = crate::routes::settings::format_settings(state)
        .await
        .map_err(reject)?;
    let obligations = PolicyEngineObligations::from_state(state);
    // BI-4 part B: open the scope remembered results are looked up in, with
    // the install's rule; `get_body` narrows it to the board's and the charts'.
    // (`cache_scope`, not `scope`: that name is BI-19's access scope above.)
    let cache_scope = crate::result_cache::CacheScope::new(
        std::sync::Arc::clone(&state.result_cache),
        format.result_cache,
        crate::result_cache::Fresh::parse(q.fresh.as_deref()),
    );
    match crate::result_cache::scoped(
        cache_scope,
        get_body(
            &state.clickhouse,
            &crate::routes::query::StatementGate::clickhouse(
                state,
                crate::routes::query::GateActor::Caller { principal, headers },
            ),
            q,
            param_filters,
            &principal.role_names,
            &placeholders,
            &obligations,
            (&time, requested, &viewer, &state.tile_slots),
        ),
    )
    .await
    {
        Ok(mut body) => {
            crate::routes::settings::add_formatting(&mut body, &format);
            // BI-1 D7: the console hides the download items for a person
            // whose every role is switched off; the routes refuse anyway.
            let level = crate::routes::dashboard_access::payload_level(
                state,
                &scope,
                q.board.as_deref().unwrap_or(store::DEFAULT_BOARD_ID),
            )
            .await;
            if let Some(map) = body.as_object_mut() {
                // BI-19 B2 (T9): what the caller may do with this dashboard, so
                // the console offers only that; the server checks it anyway.
                map.insert("access".to_owned(), json!({ "level": level.as_str() }));
                // BI-1 D1/feature decision 6: the console offers the PDF item
                // only when the deployment has a renderer and a key for its token.
                map.insert(
                    "pdfSupported".to_owned(),
                    Value::Bool(pdf_supported(&state.config)),
                );
                map.insert(
                    "canDownload".to_owned(),
                    Value::Bool(crate::routes::settings::may_download(
                        principal,
                        &format.download_denied_roles,
                    )),
                );
            }
            Ok(body)
        }
        Err(BodyError::Params(err)) => Err(reject(err)),
        Err(BodyError::NotFound) => Err(reject(ApiError::NotFound(BOARD_NOT_FOUND.to_owned()))),
        Err(BodyError::Store(err)) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            ApiJson(upstream_error::report_ch(&upstream_error::DATABASE, &err).to_json()),
        )
            .into_response()),
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "one straight-line port of a single large TS handler (spec \
              merge -> filter application -> tile execution, which BI-4 \
              part A runs side by side through `tile_pool`); splitting it \
              up would scatter one pipeline across helpers with no \
              independent reuse"
)]
async fn get_body(
    ch: &ChClient,
    gate: &crate::routes::query::StatementGate<'_>,
    q: &DashboardQuery,
    param_filters: Option<Vec<FilterDef>>,
    roles: &[String],
    placeholders: &crate::sql_rewrite::PlaceholderValues,
    obligations: &PolicyEngineObligations<'_>,
    (time, requested_grain, viewer, tile_slots): (
        &TimeContext,
        GrainRequest,
        &Viewer,
        &tokio::sync::Semaphore,
    ),
) -> Result<Value, BodyError> {
    let board = q.board.clone().unwrap_or_else(|| "default".to_owned());
    let years: Vec<i64> = q
        .year
        .as_deref()
        .unwrap_or("")
        .split(',')
        .filter_map(|s| s.trim().parse::<i64>().ok())
        .collect();
    let mut store_error: Option<String> = None;
    let (stored, boards) = match tokio::try_join!(
        store::list_stored_charts(ch, viewer),
        store::list_boards(ch, viewer)
    ) {
        Ok(v) => v,
        Err(err) => {
            store_error =
                Some(upstream_error::report_ch(&upstream_error::DATABASE, &err).to_string());
            (Vec::new(), Vec::new())
        }
    };

    // The built-in board's layout row is kept out of `list_boards`.
    let default_row = if board == store::DEFAULT_BOARD_ID {
        store::get_board(ch, store::DEFAULT_BOARD_ID, viewer)
            .await
            .unwrap_or_else(|err| {
                store_error.get_or_insert_with(|| {
                    upstream_error::report_ch(&upstream_error::DATABASE, &err).to_string()
                });
                None
            })
    } else {
        None
    };
    let board_obj = boards
        .iter()
        .find(|b| b.id == board)
        .or(default_row.as_ref());
    // BI-19 part B1 (plan D8): a dashboard the caller may not see is a 404,
    // whether it is unknown, trashed, private or left out by their rules. A
    // store failure above leaves `boards` empty and has already been recorded,
    // so it is not mistaken for a missing dashboard. The built-in board and
    // `all` (which adds the built-in tiles) are shown only to somebody with a
    // starting point.
    // BI-19 B1 review R13: the built-in check does not depend on the store
    // having answered; a viewer without a starting point is refused whatever
    // the store error, so no payload (tiles, filter values) is built for it.
    let is_builtin = board == store::DEFAULT_BOARD_ID || board == "all";
    if is_builtin && !viewer.sees_builtin() {
        return Err(BodyError::NotFound);
    }
    // GOV-17: the built-in "Main" board hides in full when any required
    // built-in or stored data dependency is unreadable — not just the tile on
    // that table. `all` keeps its visible stored boards; its built-in tiles are
    // dropped below rather than hiding the whole aggregate.
    if board == store::DEFAULT_BOARD_ID && !viewer.builtin_visible() {
        return Err(BodyError::NotFound);
    }
    if store_error.is_none() && !is_builtin && board_obj.is_none() {
        return Err(BodyError::NotFound);
    }
    // GOV-17: the in-memory predicate agrees with the generated clause. A
    // board hidden by an unreadable dependency is the same unknown board by
    // id, even if a stale or cached store row still lists it.
    if !is_builtin
        && !viewer.sees_board(
            &board,
            board_obj.map_or("", |b| b.owner_id.as_deref().unwrap_or("")),
            // SEC-96 (QA LH-ADM-18-04): the in-memory check agrees with the
            // tenant clause the store read used; a foreign board is 404.
            board_obj.map_or("", |b| b.tenant_id.as_str()),
        )
    {
        return Err(BodyError::NotFound);
    }
    let layout = board_obj.and_then(|b| b.layout.clone()).unwrap_or_default();
    // BI-18 part C: the tabs decide which filters each tile is given.
    let tabs: Vec<lakehouse_bi::layout::Tab> =
        board_obj.and_then(|b| b.tabs.clone()).unwrap_or_default();
    let filters = param_filters
        .or_else(|| board_obj.and_then(|b| b.filters.clone()))
        .unwrap_or_default();
    // BI-9: the caller's switch wins; otherwise the board's saved grain; a
    // stored value that is not a truncation is ignored, not trusted.
    let saved_grain = board_obj
        .and_then(|b| b.grain.as_deref())
        .and_then(Grain::parse)
        .filter(|g| g.is_truncation());
    let applied_grain = match requested_grain {
        GrainRequest::Switch(g) => Some(g),
        GrainRequest::Own => None,
        GrainRequest::Saved => saved_grain,
    };
    // BI-8: the calculated fields of every source, read once for the board.
    // A failed read leaves the catalog empty, so a chart that names a field
    // shows its stored statement's error instead of the whole dashboard
    // failing; the failure is reported like the chart store's.
    let field_catalog = match lakehouse_bi::fields::list_catalog_fields(ch).await {
        Ok(found) => lakehouse_bi::fields::FieldCatalog::from_fields(found),
        Err(err) => {
            store_error.get_or_insert_with(|| {
                upstream_error::report_ch(&upstream_error::DATABASE, &err).to_string()
            });
            lakehouse_bi::fields::FieldCatalog::default()
        }
    };
    // BI-11: this read's parameter values (the request's, else the board's
    // saved ones, else each default). BI-52 (plan D23-D26): the dashboard
    // page's own read keeps going when a value does not fit — that parameter
    // takes the value it has without the request and the refusal is listed in
    // `refusedParams` — while a read that produces a document or decides from
    // the numbers (`strict_params`) still refuses the whole read with a 400. A
    // store that cannot be read leaves the values empty, so only a chart that
    // names a parameter shows an error.
    let shown: Vec<lakehouse_bi::params::BoardParam> =
        board_obj.and_then(|b| b.params.clone()).unwrap_or_default();
    let loaded = crate::routes::params::load(
        ch,
        &shown,
        q.params.as_deref(),
        if q.strict_params {
            crate::routes::params::OnRefusal::Fail
        } else {
            crate::routes::params::OnRefusal::Report
        },
    )
    .await
    .map_err(BodyError::Params)?;
    if let Some(message) = &loaded.store_error {
        store_error.get_or_insert_with(|| message.clone());
    }
    let time_with_params = time.clone().with_params(loaded.values.clone());
    let read = ReadContext {
        time: &time_with_params,
        grain: applied_grain,
        fields: &field_catalog,
    };

    // The built-in tiles are served only when this tenant's
    // BUILTIN_DASHBOARD_SPEC actually loaded a non-empty catalog — see
    // lakehouse_bi::specs's module doc for why an empty/missing spec means
    // "disabled" (this replaces the retired BUILTIN_DASHBOARD_ENABLED flag).
    // `BI-39` D7: a read of one chart adds no built-in tile and keeps only that
    // stored chart. Nothing else of the read changes.
    let on_default = q.only.is_none()
        && (board == "default" || board == "all")
        && viewer.builtin_visible()
        && (!KPIS.is_empty() || !CHARTS.is_empty());
    let mut stored_for_board: Vec<&StoredChartSpec> = if board == "all" {
        // GOV-17: charts filed on Main travel with the built-in board. When
        // Main is hidden by an unreadable dependency they must not reappear
        // on the `all` aggregate through a different door.
        stored
            .iter()
            .filter(|c| {
                viewer.builtin_visible()
                    || !(c.board.is_empty() || c.board == store::DEFAULT_BOARD_ID)
            })
            .collect()
    } else {
        stored
            .iter()
            .filter(|c| c.board == board || (c.board.is_empty() && board == "default"))
            .collect()
    };
    if let Some(only) = q.only.as_deref() {
        stored_for_board.retain(|c| c.spec.id == only);
    }

    // Always loaded now: `filterFields` lists every column of every relation
    // the board reads, not only the ones an active filter touches.
    let cols = mart_columns(ch).await?;

    let sources = sources_for(ch, stored_for_board.iter().copied()).await?;
    // BI-4 part B: the scope the handler opened, narrowed to this board's own
    // rule and told the marts the board reads, so their fingerprints are read
    // in one query. With no scope open (a caller that did not ask) nothing is
    // remembered.
    let cache_scope = crate::result_cache::current().map(|scope| {
        scope
            .for_board(
                board_obj.and_then(|b| b.cache),
                cols.keys().map(|mart| format!("serving.{mart}")).collect(),
            )
            // BI-4 B review P-B1: where a calendar day ends for "Today" tiles.
            .with_zone(time.zone())
    });
    let cache_rule = cache_scope
        .as_ref()
        .map_or(Value::Null, |scope| scope.rule().to_json());
    // BI-13: the questions of a combined chart are asked as the viewer, one
    // statement each; their sources are read here, once, and a read that fails
    // only fails the questions that need it.
    let layer_sources =
        crate::routes::layers::layer_sources(ch, stored_for_board.iter().copied()).await;
    let read_as = crate::policy_engine::ReadAs::for_roles(roles, placeholders.clone());
    let read_as_ref = &read_as;
    let layer_runner = crate::routes::layers::RoleRunner {
        ch,
        gate,
        read_as: read_as_ref,
        obligations,
    };
    let layer_ctx = crate::routes::layers::LayerContext {
        runner: &layer_runner,
        years: &years,
        filters: &filters,
        cols: &cols,
        chart_sources: &sources,
        layer_sources: &layer_sources,
        read: &read,
    };
    // BI-4 part A (plan D1/D2): every tile is one future, run up to 6 at once
    // for this request and under the process's `tile_slots`. A tile's masks
    // and row filters are applied inside its own pipeline, as before, and its
    // failure is its own `error` value, so no tile can fail another. The
    // outputs come back in this order (built-ins, then stored charts), which
    // is the order the sequential loops inserted them in.
    let (years_ref, cols_ref, sources_ref, read_ref) = (&years, &cols, &sources, &read);
    let (filters_ref, tabs_ref, layout_ref) = (&filters, &tabs, &layout);
    let (values_ref, catalog_ref, layer_ctx_ref) = (&loaded.values, &field_catalog, &layer_ctx);
    let mut tiles: Vec<futures::future::BoxFuture<'_, (String, Value)>> = Vec::new();
    // BI-5 (plan D4): the tile ids in `tiles` order, so a tile the board's
    // deadline cut off can still be named.
    let mut tile_ids: Vec<String> = Vec::new();
    if on_default {
        for (id, sql_text, mart) in KPIS
            .iter()
            .map(|k| (&k.id, &k.sql, &k.mart))
            .chain(CHARTS.iter().map(|c| (&c.id, &c.sql, &c.mart)))
        {
            tile_ids.push(id.clone());
            tiles.push(Box::pin(async move {
                let sql = lakehouse_bi::builder::apply_builtin_year_filter(
                    sql_text, mart, years_ref, cols_ref,
                );
                run_spec_sql(ch, gate, id, &sql, read_as_ref, obligations).await
            }));
        }
    }
    for c in &stored_for_board {
        let c: &StoredChartSpec = c;
        tile_ids.push(c.spec.id.clone());
        let chart_rule = c.def.shape.cache;
        tiles.push(Box::pin(crate::result_cache::in_chart(
            (Some(c.spec.id.as_str()), chart_rule),
            async move {
                // BI-11: the chart as this read sees it, every parameter replaced
                // by its value; a value that does not fit is this tile's plain
                // sentence.
                let c = match effective_chart(c, cols_ref, sources_ref, read_ref) {
                    Ok(effective) => effective,
                    Err(msg) => return (c.spec.id.clone(), json!({ "error": msg })),
                };
                let c = &*c;
                // BI-18 part C: a filter tied to other tabs is not given to this
                // tile, and so is not reported as skipped on it either.
                let tile_filters = lakehouse_bi::layout::filters_for_chart(
                    filters_ref,
                    tabs_ref,
                    layout_ref,
                    &c.spec.id,
                );
                let tile_layer_ctx = crate::routes::layers::LayerContext {
                    filters: &tile_filters,
                    ..*layer_ctx_ref
                };
                let filtered = match stored_chart_sql(
                    c,
                    years_ref,
                    &tile_filters,
                    cols_ref,
                    sources_ref,
                    read_ref,
                ) {
                    Ok(filtered) => filtered,
                    Err(msg) => return (c.spec.id.clone(), json!({ "error": msg })),
                };
                let filtered = crate::routes::support::with_map_limit(filtered, c.spec.kind).await;
                // BI-5 review B1: the rows this kind may read.
                let (id, mut val) = crate::routes::support::with_tile_rows(
                    c.spec.kind,
                    &filtered.sql,
                    run_chart_spec_sql(
                        ch,
                        gate,
                        &c.spec.id,
                        c,
                        &filtered.sql,
                        read_as_ref,
                        obligations,
                    ),
                )
                .await;
                let skipped = &filtered.skipped;
                crate::routes::support::annotate_params(&mut val, c, values_ref);
                crate::routes::support::annotate_grain(&mut val, &filtered, c);
                // BI-50 (QA LH-BI-9-05): the mark a chart the dashboard's
                // grain switch left unchanged carries, with its reason.
                crate::routes::support::annotate_grain_switch(
                    &mut val,
                    c,
                    filtered.grain,
                    read_ref.grain,
                    (cols_ref, sources_ref),
                );
                crate::routes::support::annotate_table(
                    ch,
                    gate,
                    &mut val,
                    &filtered,
                    (read_as_ref, obligations),
                )
                .await;
                crate::routes::layers::annotate_layers(
                    &tile_layer_ctx,
                    &mut val,
                    c,
                    filtered.grain,
                )
                .await;
                crate::routes::support::annotate_metric_labels(
                    &mut val,
                    c,
                    catalog_ref,
                    Some((cols_ref, sources_ref)),
                );
                // The tile still renders; this only lets it say which active
                // filters its data cannot honour (no such column, or a type that
                // does not fit).
                if !skipped.is_empty()
                    && let Value::Object(tile) = &mut val
                {
                    tile.insert("filtersSkipped".to_owned(), json!(skipped));
                }
                (id, val)
            },
        )));
    }
    let mut results = Map::new();
    // BI-5 (plan D4): a board that outlasts `ceil(tiles / 6)` rounds of the
    // caller's time limit answers the tiles that finished and says "not
    // reached in time" for the rest, rather than a bare 408.
    let run = crate::query_limits::QueryRun::current_or_detached();
    let limit = run
        .limits()
        .await
        .map_or(crate::query_limits::BOARD_DEADLINE_CAP, |limits| {
            limits.timeout
        });
    let deadline =
        tokio::time::Instant::now() + crate::query_limits::board_deadline(tiles.len(), limit);
    let unreached = |i: usize| {
        (
            tile_ids[i].clone(),
            json!({ "error": crate::query_limits::NOT_REACHED_SENTENCE }),
        )
    };
    let running = crate::tile_pool::run_tiles_until(tile_slots, tiles, deadline, &unreached);
    let finished = match cache_scope {
        Some(scope) => crate::result_cache::scoped(scope, running).await,
        None => running.await,
    };
    for (id, val) in finished {
        results.insert(id, val);
    }

    let filter_columns: Vec<String> = {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for c in &stored_for_board {
            let dim = &c.def.dimension;
            // BI-11: a chart whose dimension is a parameter has no one column
            // to filter by.
            if !dim.is_empty()
                && lakehouse_bi::params::slot_param(dim).is_none()
                && seen.insert(dim.clone())
            {
                out.push(dim.clone());
            }
        }
        out
    };

    let mut boards_out = vec![json!({ "id": "default", "name": "Main" })];
    for b in &boards {
        let mut entry = json!({ "id": b.id, "name": b.name, "folderId": b.folder_id });
        // BI-18 part C review fix (SHOULD-FIX) R11: the page needs to know a
        // dashboard is in a personal space; the key is absent for every other.
        if let (Some(owner), Some(map)) = (&b.owner_id, entry.as_object_mut()) {
            map.insert("ownerId".to_owned(), json!(owner));
        }
        boards_out.push(entry);
    }

    let kpis_out: Vec<Value> = if on_default {
        KPIS.iter()
            .map(|k| json!({ "id": k.id, "title": k.title, "caption": k.caption, "format": k.format }))
            .collect()
    } else {
        Vec::new()
    };

    let mut charts_out: Vec<Value> = Vec::new();
    if on_default {
        for c in CHARTS.iter() {
            let mut rendered = serde_json::to_value(to_render_spec(c, ChartSource::Builtin))
                .unwrap_or_else(|_| json!({}));
            rendered["board"] = json!("default");
            charts_out.push(rendered);
        }
    }
    for c in &stored_for_board {
        // BI-11: the render spec names the columns this read gave the chart's
        // parameter slots, so the console reads the rows by those names; the
        // definition stays the one the editor wrote.
        let effective = effective_chart(c, &cols, &sources, &read);
        let mut rendered = match &effective {
            Ok(e) => render_stored_spec(&e.spec, e.source),
            Err(_) => render_stored_spec(&c.spec, c.source),
        };
        rendered["board"] = json!(c.board);
        rendered["def"] = serde_json::to_value(&c.def).unwrap_or_else(|_| json!({}));
        if let Ok(e) = &effective
            && lakehouse_bi::params::changes_statement(&c.def)
        {
            rendered["resolved"] = crate::routes::support::resolved_json(e);
        }
        charts_out.push(rendered);
    }

    let mut body = json!({
        "board": board,
        "years": years,
        "layout": layout_to_json(&layout),
        "filters": filters,
        "filterColumns": filter_columns,
        "filterFields": filter_fields(&stored_for_board, &cols, &sources),
        // The saved default, which `filters` is not when the caller passed
        // its own: the console compares the two to offer Save and Reset.
        "defaultFilters": board_obj.and_then(|b| b.filters.clone()).unwrap_or_default(),
        // BI-9: the grain an editor saved for the board (`""` when none), the
        // one this response applied, and the zone and first day it used, so
        // the console labels buckets the way the server cut them.
        "grain": saved_grain.map_or("", Grain::as_str),
        "appliedGrain": applied_grain.map(Grain::as_str),
        "reporting": {
            "timeZone": time.zone(),
            "weekStart": time.week_start().as_str(),
        },
        // BI-18·B: the interval an editor saved; 0 when none, so the
        // console starts from "off" without a second request.
        "refreshSeconds": board_obj.and_then(|b| b.refresh_seconds).unwrap_or(0),
        // BI-4 part B: the freshness rule in force for this board (its own,
        // else the install's), which the console states under the Refresh
        // button; `null` when the caller opened no cache scope.
        "cacheRule": cache_rule,
        // The board's own rule, for the Freshness dialog; `null` follows the install.
        "boardCacheRule": board_obj.and_then(|b| b.cache).map(lakehouse_bi::cache_rule::CacheRule::to_json),
        // BI-11: the controls the board shows (the definition and this read's
        // value), the value each has without a request (the saved default the
        // console compares with), and every parameter's value for this read.
        "params": crate::routes::params::controls(&shown, &loaded.values),
        "defaultParams": crate::routes::params::saved_values(&loaded.defs, &shown),
        "appliedParams": loaded.values.values_json(),
        // BI-52 (QA LH-BI-11-05, plan D26): the parameters whose requested
        // value did not fit, with the fixed sentence; empty when there are
        // none. Never on a read that refused the whole request (that one
        // answers 400 before here).
        "refusedParams": loaded.refused,
        "boards": boards_out,
        "kpis": kpis_out,
        "charts": charts_out,
        "results": results,
        "storeError": store_error,
    });
    // BI-18 part C: left off when there are none, so the payload of a board
    // saved before tabs and phone layouts is the one it always was.
    if let Some(map) = body.as_object_mut() {
        if !tabs.is_empty() {
            map.insert("tabs".to_owned(), json!(tabs));
        }
        if let Some(phone) = board_obj
            .and_then(|b| b.phone_layout.as_ref())
            .filter(|p| !p.is_empty())
        {
            map.insert("phoneLayout".to_owned(), json!(phone));
        }
        // BI-17 part A (D6): left off when the board follows the console, so
        // a board saved before themes has the payload it always had.
        if let Some(theme) = board_obj.and_then(|b| b.theme.as_ref()) {
            map.insert("theme".to_owned(), json!(theme));
        }
        if let Some(font) = board_obj.and_then(|b| b.font.as_ref()) {
            map.insert("font".to_owned(), json!(font));
        }
    }
    Ok(body)
}

/// Parse the `filters` query parameter. Absent or blank means "use the
/// board's saved filters"; anything else must be a valid filter list.
///
/// # Errors
///
/// 400 with a message of ours when the text is not a JSON filter list or a
/// filter fails [`validate_filters`].
/// Whether `raw` is a `filters` text `GET /api/dashboard` would accept, so a
/// route that only forwards the text (the PDF's token) refuses a bad one at
/// once, with the page's own sentence.
///
/// # Errors
///
/// 400 with the sentence `GET /api/dashboard` gives.
pub(crate) fn check_filters_text(raw: Option<&str>) -> Result<(), ApiError> {
    parse_filters_param(raw).map(|_| ())
}

fn parse_filters_param(raw: Option<&str>) -> Result<Option<Vec<FilterDef>>, ApiError> {
    let Some(raw) = raw.map(str::trim).filter(|r| !r.is_empty()) else {
        return Ok(None);
    };
    let filters: Vec<FilterDef> = serde_json::from_str(raw)
        .map_err(|err| ApiError::BadRequest(format!("filters is invalid: {err}")))?;
    validate_filters(&filters).map_err(ApiError::BadRequest)?;
    Ok(Some(filters))
}

/// Every column a dashboard filter can target: the union of the columns of
/// the relations the board's charts read (marts and SQL sources), with the
/// kind the filter editor should offer and how many tiles have the column.
/// A text tile reads nothing and a chart over unknown columns adds none.
///
/// When two relations disagree on a column's kind the first chart's wins;
/// the tiles it does not fit report `wrong_type` rather than being coerced.
pub(crate) fn filter_fields(
    charts: &[&StoredChartSpec],
    mart_cols: &HashMap<String, RelationColumns>,
    sources: &HashMap<String, lakehouse_bi::sources::SqlSource>,
) -> Vec<Value> {
    let mut by_column: BTreeMap<String, (ColumnKind, usize)> = BTreeMap::new();
    for c in charts {
        if c.spec.kind.is_static() {
            continue;
        }
        let source_cols;
        let cols = if let Some(id) = c.def.sql_source.as_deref() {
            let Some(source) = sources.get(id) else {
                continue;
            };
            source_cols = source.column_kinds();
            &source_cols
        } else if !c.def.shape.joins_list().is_empty() {
            // BI-7: a joined chart's columns are the flat relation's, so a
            // dashboard filter can name a joined column as `table__column`.
            let Ok(mart) = lakehouse_core::ident::Ident::new(c.def.mart.clone()) else {
                continue;
            };
            let Ok(joined) =
                lakehouse_bi::joins::chart_relation(&mart, c.def.shape.joins_list(), mart_cols)
            else {
                continue;
            };
            source_cols = joined.cols;
            &source_cols
        } else if let Some(cols) = mart_cols.get(&c.def.mart) {
            cols
        } else {
            continue;
        };
        // BI-13: a filter reaches the columns of the chart's other questions
        // too, so those are offered; a tile counts once for a column.
        let mut tile: BTreeMap<&str, ColumnKind> =
            cols.iter().map(|(n, k)| (n.as_str(), *k)).collect();
        for layer in c.def.shape.layers_list() {
            if layer.sql_source.is_none()
                && layer.joins.as_ref().is_none_or(Vec::is_empty)
                && let Some(layer_cols) = mart_cols.get(&layer.mart)
            {
                for (name, kind) in layer_cols {
                    tile.entry(name.as_str()).or_insert(*kind);
                }
            }
        }
        for (name, kind) in tile {
            by_column
                .entry(name.to_owned())
                .and_modify(|(_, tiles)| *tiles += 1)
                .or_insert((kind, 1));
        }
    }
    by_column
        .into_iter()
        .map(|(column, (kind, tiles))| json!({ "column": column, "kind": kind, "tiles": tiles }))
        .collect()
}

/// The layout as the payload carries it: `{ chartId: { x, y, w, h, tab? } }`,
/// `tab` only on a tile that names one (`BI-18` part C). Shared with the embed
/// and public payloads so the three agree.
pub(crate) fn layout_to_json(layout: &LayoutMap) -> Value {
    serde_json::to_value(layout).unwrap_or_else(|_| json!({}))
}

// ── /api/dashboard/specs ────────────────────────────────────────────────

/// `GET /api/dashboard/specs` — every stored chart, in render shape.
pub async fn specs_list(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
) -> Response {
    // BI-19 part B1: the charts of a restricted dashboard are not the caller's.
    let viewer = match viewer_for(&state, &principal).await {
        Ok(viewer) => viewer,
        Err(err) => return crate::error::ApiRejection(err).into_response(),
    };
    match store::list_stored_charts(&state.clickhouse, &viewer).await {
        Ok(stored) => {
            let charts: Vec<Value> = stored.iter().map(render_stored_chart).collect();
            (StatusCode::OK, ApiJson(json!({ "charts": charts }))).into_response()
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            ApiJson(upstream_error::report_ch(&upstream_error::DATABASE, &err).to_json()),
        )
            .into_response(),
    }
}

fn render_stored_chart(c: &StoredChartSpec) -> Value {
    let mut rendered = render_stored_spec(&c.spec, c.source);
    rendered["board"] = json!(c.board);
    rendered["def"] = serde_json::to_value(&c.def).unwrap_or_else(|_| json!({}));
    rendered["hasYear"] = json!(c.has_year);
    rendered["createdBy"] = json!(c.created_by);
    rendered["createdAt"] = json!(c.created_at);
    rendered
}

fn parse_chart_input(body: &Bytes) -> Result<ChartInput, ApiError> {
    serde_json::from_slice(body)
        .map_err(|_err| ApiError::BadRequest("body JSON is invalid".to_owned()))
}

/// `POST /api/dashboard/specs` — create a chart from high-level input.
///
/// # Errors
///
/// 400 on an unparseable body or a `lakehouse_bi` validation/`ClickHouse`
/// failure, matching the `TypeScript`'s single `catch` around both; 422 with
/// the limit's sentence when the chart's own statement ended at the caller's
/// time limit (`BI-45`, plan D5), in which case nothing is stored.
pub async fn specs_create(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<ApiJson<Value>> {
    // BI-19 B2 (plan D8): a caller who holds less than `edit` everywhere is
    // refused first, whatever the request says.
    crate::routes::dashboard_access::require_can_ever(&state, &principal, Level::Edit).await?;
    let input = parse_chart_input(&body)?;
    // BI-18 part C, part 2: a chart cannot be put on a dashboard that is in
    // the trash or in somebody else's personal space.
    // BI-19 B1 review R5: the resolved viewer, so a restricted dashboard is a 404.
    // BI-19 B2 (plan D8): and `edit` on that dashboard, else 403.
    let scope = crate::routes::dashboard_access::scope_for_write(&state, &principal).await?;
    require_chart_board(&state.clickhouse, input.board.as_deref(), &scope.viewer).await?;
    crate::routes::dashboard_access::require_board_level(
        &state,
        &scope,
        input.board.as_deref().unwrap_or_default(),
        Level::Edit,
    )
    .await?;
    // BI-19 B2 re-review S4-b: a source in a folder the caller cannot see is
    // the unknown-source answer, as for the sources routes.
    store::ensure_sources_visible(&state.clickhouse, &input, &scope.viewer, &[])
        .await
        .map_err(|err| crate::routes::dashboard_folders::classify_bi_error(&err))?;
    let time = crate::routes::settings::time_context(&state).await?;
    let spec = store::spec_from_input(
        &state.clickhouse,
        &input,
        ChartSource::Ui,
        "ui",
        None,
        &time,
    )
    .await
    .map_err(|err| crate::routes::dashboard_folders::classify_bi_error(&err))?;
    // SEC-90 Opus R1 review fix (BLOCKER 1): adding a chart onto an already
    // embed-enabled board must pass embed publisher coverage before any write.
    crate::dashboard_visibility::check_embed_chart_write(&state, &principal, &headers, &spec)
        .await?;
    // QA `LH-BI-5-01` (`BI-45`, plan D5): the statement is checked under the
    // caller's limit, and a limit that ends it is a 422 with the sentence
    // instead of a stored chart.
    // SEC-96 (QA LH-ADM-18-04): the tile records the caller's tenant. A chart
    // is read in its own tenant OR through its dashboard's, so a board shared
    // with another of the caller's tenants still shows it.
    let tenant = crate::routes::dashboard_access::first_tenant(&principal);
    crate::routes::support::insert_chart_checked(&state.clickhouse, &spec, &tenant)
        .await
        .map_err(|failure| {
            crate::routes::support::failure_as_api_error(failure, |err| {
                upstream_error::ch_error_as(
                    &upstream_error::DATABASE,
                    err,
                    upstream_error::FailedAs::BadRequest,
                )
            })
        })?;
    place_new_chart(&state.clickhouse, &spec.board, &spec.spec.id).await;
    snapshot(&state.clickhouse, &spec.board, &principal).await;
    Ok(ApiJson(
        json!({ "ok": true, "chart": render_stored_spec(&spec.spec, ChartSource::Ui) }),
    ))
}

/// The definition `specs_preview` runs: a drill rebuilt from the saved chart, or
/// the posted definition.
///
/// `BI-19` B1 review R2 (and R9): a drill reads a saved chart, so it goes
/// through the resolved viewer. A chart of a restricted dashboard the caller
/// cannot see is the same 404 as an unknown chart (no existence oracle), and
/// somebody who holds only a rule can still drill the charts it shows them.
/// Any other preview reads any table, so `SEC-104` (`LH-BI-58-04`) requires
/// the right to author a chart — `dashboard:write`, or an `edit` rule on some
/// dashboard (`BI-19` B2) — rather than only `dashboard:read`: a Dashboard
/// Viewer has "no ad-hoc query access" (seed `0002_seed_identity.sql`). The
/// route stays "signed in" only so that a drill works for a viewer or a
/// rule-only person.
async fn preview_input(
    state: &AppState,
    principal: &Principal,
    raw: Value,
) -> Result<ChartInput, ApiError> {
    if raw.get("drillOf").is_some() {
        let viewer = crate::routes::dashboard_access::viewer_for(state, principal).await?;
        return crate::routes::drill::drill_input(&state.clickhouse, raw, &viewer).await;
    }
    // `SEC-104` (`LH-BI-58-04`): an ad-hoc preview is authoring a chart, not
    // reading one. `require_can_ever` is the `BI-19` B2 guard the write
    // handlers use: it refuses a Dashboard Viewer (403) before the body is
    // parsed, and admits `dashboard:write` or an `edit` rule on a dashboard.
    crate::routes::dashboard_access::require_can_ever(state, principal, Level::Edit).await?;
    serde_json::from_value(raw)
        .map_err(|_err| ApiError::BadRequest("body JSON is invalid".to_owned()))
}

/// `SEC-110` (`LH-BI-14-03`): the marts a preview reads, from the caller's
/// definition. Static tiles read no table; a chart over a SQL source reads its
/// marts through the source gate, but joined/layer marts are still checked.
fn preview_marts(input: &ChartInput) -> Vec<String> {
    if input.kind.is_static() {
        return Vec::new();
    }
    let mut marts = Vec::new();
    let mut push = |mart: &str| {
        let mart = mart.trim();
        if !mart.is_empty() && !marts.iter().any(|m: &String| m.eq_ignore_ascii_case(mart)) {
            marts.push(mart.to_owned());
        }
    };
    if input
        .sql_source
        .as_deref()
        .map(str::trim)
        .is_none_or(str::is_empty)
    {
        push(&input.mart);
    }
    for join in input.shape.joins_list() {
        push(&join.mart);
    }
    for layer in input.shape.layers_list() {
        if layer
            .sql_source
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
        {
            push(&layer.mart);
        }
    }
    marts
}

/// `SEC-110` (`LH-BI-58-05`): every mart the preview names must be readable
/// (`GOV-7`) BEFORE any metric/column validation (`spec_from_input` reads
/// columns there). A hidden mart answers the same fixed `404` as an unknown
/// one; a wrong column name can therefore never turn a forbidden mart into a
/// 400 validation oracle. The tenant statement gate continues to run before
/// execution, as before.
async fn preview_marts_visible(
    state: &AppState,
    principal: &Principal,
    input: &ChartInput,
) -> Result<(), ApiError> {
    let marts = preview_marts(input);
    if marts.is_empty() {
        return Ok(());
    }
    let access = crate::routes::catalog::table_access_for(state, principal).await?;
    for mart in &marts {
        let key = serving_key(mart);
        if !access.allows_key(&key) {
            return Err(mart_not_found(mart));
        }
    }
    Ok(())
}

/// `BI-19` B2 re-review S4-b: the preview reads the named source's rows, so a
/// hidden source is the unknown-source answer here too. A drill rebuilds a
/// saved chart's own definition (the dashboard governs it, and `drill_input`
/// read it through the viewer).
///
/// `SEC-104` (`LH-BI-58-04`): only an authoring preview reaches here, and
/// `dashboard:write` alone is one of its starting points, so the viewer comes
/// from [`viewer_for_write`](crate::routes::dashboard_access::viewer_for_write)
/// (as on the source write routes) rather than `viewer_for`, which would
/// refuse a `dashboard:write` holder with no `dashboard:read`.
async fn preview_sources_visible(
    state: &AppState,
    principal: &Principal,
    input: &ChartInput,
    is_drill: bool,
) -> Result<(), ApiError> {
    if is_drill {
        return Ok(());
    }
    let viewer = crate::routes::dashboard_access::viewer_for_write(state, principal).await?;
    store::ensure_sources_visible(&state.clickhouse, input, &viewer, &[])
        .await
        .map_err(|err| crate::routes::dashboard_folders::classify_bi_error(&err))
}

/// `POST /api/dashboard/specs/preview` — validate and execute a chart input
/// without persisting it. The builder uses this to show the user the actual
/// result before the chart is added to a dashboard.
///
/// Same posture as [`get`]: `Policy::RequiresAuth` (with the authoring right
/// — `dashboard:write` or an `edit` rule — checked here for everything but a
/// drill, `SEC-104` / `LH-BI-58-04`; `BI-19` B1 review R2) guarantees a real
/// `Extension<Principal>`, whose
/// `role_names`/id/tenant ids are threaded into [`run_spec_sql`] so a
/// preview is masked/row-filtered exactly like the persisted tile would be.
#[allow(
    clippy::too_many_lines,
    reason = "one straight-line handler (parse, build the spec, run it as the viewer, annotate); the BI-5 review B1 row-cap wrapper took it from 100 to 103"
)]
pub async fn specs_preview(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<ApiJson<Value>> {
    // BI-10: a drill request names a saved chart and a level; the server builds
    // the definition from the saved one (`routes::drill`), so a reader cannot
    // use the preview to read another table or to drop the chart's filters.
    let mut raw: Value = serde_json::from_slice(&body)
        .map_err(|_err| ApiError::BadRequest("body JSON is invalid".to_owned()))?;
    // BI-11: the values the builder previews with, a JSON object beside the
    // chart (not part of its definition). Checked against the definitions;
    // a value that does not fit is a 400.
    let sent_params = raw.as_object_mut().and_then(|o| o.remove("params"));
    let is_drill = raw.get("drillOf").is_some();
    let input = preview_input(&state, &principal, raw).await?;
    // `SEC-110`: the mart table-access gate runs before params/metric/column
    // validation, so a hidden mart and an unknown one answer the same 404.
    preview_marts_visible(&state, &principal, &input).await?;
    let time = crate::routes::settings::time_context(&state).await?;
    let loaded = if sent_params.is_some() || input.uses_params() {
        let text = sent_params.as_ref().map(ToString::to_string);
        Some(
            crate::routes::params::load(
                &state.clickhouse,
                &[],
                text.as_deref(),
                crate::routes::params::OnRefusal::Fail,
            )
            .await?,
        )
    } else {
        None
    };
    let time = match &loaded {
        Some(l) if l.store_error.is_none() => time.with_params(l.values.clone()),
        _ => time,
    };
    preview_sources_visible(&state, &principal, &input, is_drill).await?;
    let spec = match store::spec_from_input(
        &state.clickhouse,
        &input,
        ChartSource::Ui,
        "ui",
        None,
        &time,
    )
    .await
    {
        Ok(spec) => spec,
        // `SEC-110`: an unknown mart is the same fixed 404 as a forbidden one
        // (and before any column validation can turn it into a 400 oracle).
        Err(lakehouse_bi::store::BiError::Validation(msg))
            if msg.starts_with("Gold mart '") && msg.ends_with("' not found in serving.") =>
        {
            return Err(ApiError::NotFound(msg).into());
        }
        Err(err) => {
            return Err(crate::routes::dashboard_folders::classify_bi_error(&err).into());
        }
    };
    let placeholders = crate::sql_rewrite::PlaceholderValues {
        principal_id: Some(principal.id.uuid().to_string()),
        principal_tenant_ids: principal
            .tenant_ids
            .iter()
            .map(ToString::to_string)
            .collect(),
    };
    let obligations = PolicyEngineObligations::from_state(&state);
    // `SEC-50` slice 2 M4: the preview is the caller's own read, so it is
    // gated as the caller — with the request's headers, so an `X-Tenant`
    // header selects the tenant the preview reads as.
    let gate = crate::routes::query::StatementGate::clickhouse(
        &state,
        crate::routes::query::GateActor::Caller {
            principal: &principal,
            headers: &headers,
        },
    );
    let read_as = crate::policy_engine::ReadAs::for_roles(&principal.role_names, placeholders);
    // BI-5 review B1: the preview reads as many rows as the tile will.
    let (_, mut result) = crate::routes::support::with_tile_rows(
        spec.spec.kind,
        &spec.spec.sql,
        run_chart_spec_sql(
            &state.clickhouse,
            &gate,
            &spec.spec.id,
            &spec,
            &spec.spec.sql,
            &read_as,
            &obligations,
        ),
    )
    .await;
    crate::routes::support::annotate_saved_grain(&mut result, &spec);
    crate::routes::support::annotate_saved_table(&mut result, &spec);
    if spec.def.measures.has_metrics()
        && let Ok(entries) = lakehouse_bi::fields::list_catalog_fields(&state.clickhouse).await
    {
        crate::routes::support::annotate_metric_period(&mut result, &spec, &entries);
        // BI-2 review fix (SHOULD-FIX) R3: the preview's measures are marked,
        // so no source columns are needed.
        crate::routes::support::annotate_metric_labels(
            &mut result,
            &spec,
            &lakehouse_bi::fields::FieldCatalog::from_fields(entries),
            None,
        );
    }
    crate::routes::support::annotate_params(&mut result, &spec, time.params());
    // BI-13: the chart's other questions, each as the viewer.
    let layer_runner = crate::routes::layers::RoleRunner {
        ch: &state.clickhouse,
        gate: &gate,
        read_as: &read_as,
        obligations: &obligations,
    };
    crate::routes::layers::annotate_preview_layers(
        &state.clickhouse,
        &mut result,
        &spec,
        &time,
        &layer_runner,
    )
    .await;
    let bin_reads =
        crate::routes::support::preview_bin_reads(&state.clickhouse, &spec, &time).await;
    crate::routes::support::annotate_bins(
        &state.clickhouse,
        &gate,
        &mut result,
        &bin_reads,
        (&read_as, &obligations),
    )
    .await;
    // BI-6 part 2: the last result's rows for the table beside the chart.
    let rows = crate::routes::support::preview_rows(
        &state.clickhouse,
        &gate,
        &spec,
        &result,
        (&read_as, &obligations),
    )
    .await;
    Ok(ApiJson(json!({
        "spec": render_stored_spec(&spec.spec, ChartSource::Ui),
        "result": result,
        "previewRows": rows,
    })))
}

/// `PUT /api/dashboard/specs` — edit a stored chart, keeping its id.
///
/// The `TypeScript` handler (`specs/route.ts::PUT`) parses the body as
/// loose JSON, checks `id` first, and only THEN builds/validates a
/// `ChartInput` from it (`specFromInput` coerces missing fields with `??`
/// rather than failing). Deserializing straight into a `#[serde(flatten)]
/// ChartInput` here would invert that order — a body missing `mart`/`kind`/
/// etc. but ALSO missing `id` would fail on the strict `ChartInput` shape
/// before ever reaching the `id` check, reporting "body JSON is invalid"
/// instead of "id is required for edit" (caught by the parity corpus:
/// `dashboard-specs-edit-missing-id` sends `{"title":"x"}`). Parsing to a
/// bare [`Value`] first and checking `id` before the strict decode restores
/// the TS precedence.
///
/// # Errors
///
/// 400 on an unparseable body, a missing `id`, or a validation/`ClickHouse`
/// failure; 422 with the limit's sentence when the chart's own statement ended
/// at the caller's time limit (`BI-45`, plan D5), in which case the stored
/// chart is left as it was.
pub async fn specs_update(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<ApiJson<Value>> {
    // BI-19 B2 (plan D8): a caller who holds less than `edit` everywhere is
    // refused first, whatever the request says.
    crate::routes::dashboard_access::require_can_ever(&state, &principal, Level::Edit).await?;
    let raw: Value = serde_json::from_slice(&body)
        .map_err(|_err| ApiError::BadRequest("body JSON is invalid".to_owned()))?;
    let id = raw
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let Some(id) = id else {
        return Err(ApiError::BadRequest("id is required for edit".to_owned()).into());
    };
    let input: ChartInput = serde_json::from_value(raw)
        .map_err(|_err| ApiError::BadRequest("body JSON is invalid".to_owned()))?;
    // BI-18 part C, part 2: an edit may not reach a chart in the trash (it
    // would bring it back without a restore) or on somebody else's personal
    // board, nor move a chart onto such a board.
    // BI-19 B1 review R5: the resolved viewer, so a restricted dashboard is a 404.
    // BI-19 B2 (plan D8): `edit` on the dashboard the chart is on, and on the one
    // it moves to; visible-but-below is a 403.
    let scope = crate::routes::dashboard_access::scope_for_write(&state, &principal).await?;
    let ch = &state.clickhouse;
    let old_board = require_editable_chart(ch, &id, &scope.viewer).await?;
    crate::routes::dashboard_access::require_board_level(&state, &scope, &old_board, Level::Edit)
        .await?;
    require_chart_board(ch, input.board.as_deref(), &scope.viewer).await?;
    crate::routes::dashboard_access::require_board_level(
        &state,
        &scope,
        input.board.as_deref().unwrap_or_default(),
        Level::Edit,
    )
    .await?;
    // BI-19 B2 re-review S4-b: a source the chart does not already read must be
    // one the caller may see. What it reads now stays (the dashboard governs).
    let already = store::list_stored_charts(ch, &scope.viewer)
        .await
        .map_err(|err| classify_dashboard_ch_error(&err))?
        .into_iter()
        .find(|c| c.spec.id == id)
        .map(|c| store::sql_sources_named(&c.def))
        .unwrap_or_default();
    store::ensure_sources_visible(ch, &input, &scope.viewer, &already)
        .await
        .map_err(|err| crate::routes::dashboard_folders::classify_bi_error(&err))?;
    let time = crate::routes::settings::time_context(&state).await?;
    let spec = store::spec_from_input(ch, &input, ChartSource::Ui, "ui", Some(id), &time)
        .await
        .map_err(|err| crate::routes::dashboard_folders::classify_bi_error(&err))?;
    // SEC-90 Opus R1 review fix (BLOCKER 1): editing or moving a chart onto an
    // already embed-enabled board must pass embed publisher coverage before
    // any write.
    crate::dashboard_visibility::check_embed_chart_write(&state, &principal, &headers, &spec)
        .await?;
    // QA `LH-BI-5-01` (`BI-45`, plan D5): as a create, the statement runs once
    // under the caller's limit first; a limit that ends it is a 422 with the
    // sentence and the old chart stays as it was.
    // SEC-96 (QA LH-ADM-18-04): the tile records the caller's tenant (see the
    // create path).
    let tenant = crate::routes::dashboard_access::first_tenant(&principal);
    crate::routes::support::insert_chart_checked(ch, &spec, &tenant)
        .await
        .map_err(|failure| {
            crate::routes::support::failure_as_api_error(failure, |err| {
                upstream_error::ch_error_as(
                    &upstream_error::DATABASE,
                    err,
                    upstream_error::FailedAs::BadRequest,
                )
            })
        })?;
    // The board it left changed too, when the edit moved it.
    if old_board != spec.board {
        snapshot(ch, &old_board, &principal).await;
    }
    snapshot(ch, &spec.board, &principal).await;
    Ok(ApiJson(
        json!({ "ok": true, "chart": render_stored_spec(&spec.spec, ChartSource::Ui) }),
    ))
}

/// Query parameters for `DELETE /api/dashboard/specs` / `/boards`
/// (`?id=`).
#[derive(Debug, Deserialize)]
pub struct IdQuery {
    #[serde(default)]
    id: Option<String>,
}

impl IdQuery {
    /// Build a query for `id`, so a copilot tool that already parsed
    /// `id` from the call's args can call the same handler the console
    /// route does, without copying the `?id=` query shape (plan 20:
    /// the tool calls the route, not the store, so the route's 400
    /// for an empty/`"default"` id runs there too). Visible only
    /// inside `crate::routes`, per plan 20 Decisions line 72-73
    /// ("make it `pub(in crate::routes)`").
    pub(in crate::routes) fn new(id: impl Into<String>) -> Self {
        Self {
            id: Some(id.into()),
        }
    }
}

/// `DELETE /api/dashboard/specs?id=` — soft-delete a stored chart.
///
/// # Errors
///
/// 400 [`ApiError::BadRequest`] when `id` is missing; 500
/// [`ApiError::Internal`] on a `ClickHouse` failure.
pub async fn specs_delete(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Query(q): Query<IdQuery>,
) -> ApiResult<ApiJson<Value>> {
    // BI-19 B2 (plan D8): a caller who holds less than `edit` everywhere is
    // refused first, whatever the request says.
    crate::routes::dashboard_access::require_can_ever(&state, &principal, Level::Edit).await?;
    let Some(id) = q.id.filter(|s| !s.is_empty()) else {
        return Err(ApiError::BadRequest("id is required".to_owned()).into());
    };
    // A chart the caller may not see is answered like one that does not exist:
    // `ok`, and nothing is deleted (BI-18 part C, part 2).
    let ch = &state.clickhouse;
    // BI-19 B1 review R5: the resolved viewer; a chart on a dashboard the caller
    // cannot see is answered like one that does not exist.
    let scope = crate::routes::dashboard_access::scope_for_write(&state, &principal).await?;
    let Some(board) = visible_live_chart_board(ch, &id, &scope.viewer).await? else {
        return Ok(ApiJson(json!({ "ok": true })));
    };
    // BI-19 B2 (plan D8): seen, so `edit` is checked (403 below it).
    crate::routes::dashboard_access::require_board_level(&state, &scope, &board, Level::Edit)
        .await?;
    store::delete_chart(ch, &id, &principal.display_name)
        .await
        .map_err(|err| {
            upstream_error::ch_error_as(
                &upstream_error::DATABASE,
                &err,
                upstream_error::FailedAs::Internal,
            )
        })?;
    drop_tile(ch, &board, &id).await;
    snapshot(ch, &board, &principal).await;
    Ok(ApiJson(json!({ "ok": true })))
}

// ── /api/dashboard/boards ───────────────────────────────────────────────

/// `GET /api/dashboard/boards` — every dashboard, `default` first.
///
/// Each board carries a `chartCount`. It is computed here rather than
/// stored: the number of tiles on a board is derived from `console.bi_chart`
/// and would go stale the moment a chart is added, moved between boards, or
/// deleted. The built-in board's count comes from the compiled-in specs,
/// which is where its tiles actually come from.
pub async fn boards_list(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
) -> Response {
    let ch = &state.clickhouse;
    // BI-19 part B1: the list holds the dashboards the caller's rules leave them.
    let viewer = match viewer_for(&state, &principal).await {
        Ok(viewer) => viewer,
        Err(err) => return crate::error::ApiRejection(err).into_response(),
    };
    let (boards, stored) = match tokio::try_join!(
        store::list_boards(ch, &viewer),
        store::list_stored_charts(ch, &viewer)
    ) {
        Ok(pair) => pair,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                ApiJson(upstream_error::report_ch(&upstream_error::DATABASE, &err).to_json()),
            )
                .into_response();
        }
    };
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for c in &stored {
        *counts.entry(c.board.as_str()).or_default() += 1;
    }
    // Counted the same way the payload decides to serve them: an empty
    // catalogue means this tenant's BUILTIN_DASHBOARD_SPEC never loaded, so
    // the built-in board has no tiles to report.
    let builtin_tiles = CHARTS.len() + KPIS.len();
    // The built-in board has no rule of its own: it belongs to the starting
    // point, so somebody who sees only what they were given does not get it.
    let mut out = Vec::new();
    if viewer.sees_builtin_board() {
        out.push(json!({
            "id": store::DEFAULT_BOARD_ID,
            "name": "Main",
            "layout": {},
            "chartCount": builtin_tiles + counts.get(store::DEFAULT_BOARD_ID).copied().unwrap_or(0),
            "builtin": true,
        }));
    }
    // BI-19 part A (plan D1): the list's "public" mark and the delete warning
    // read the live links from Postgres, never the dashboard row. `Board` does
    // not serialise its old `public_token`, so a board without a live link has
    // no `publicToken` at all.
    let links = crate::routes::public_links::live_tokens(&state).await;
    out.extend(boards.iter().map(|b| {
        let mut value = serde_json::to_value(b).unwrap_or_else(|_| json!({}));
        if let Some(obj) = value.as_object_mut() {
            obj.insert(
                "chartCount".to_owned(),
                json!(counts.get(b.id.as_str()).copied().unwrap_or(0)),
            );
            obj.insert("builtin".to_owned(), json!(false));
            if let Some(token) = links.get(b.id.as_str()) {
                obj.insert("publicToken".to_owned(), json!(token));
            }
        }
        value
    }));
    (StatusCode::OK, ApiJson(json!({ "boards": out }))).into_response()
}

/// `SEC-96`: the tenant a board (or the personal space that holds one) is
/// written in. Empty when nobody is attached — the AI tool surface creates
/// boards with no principal, and a row with no tenant is read as the shared
/// catalog's own rather than guessed into somebody else's.
fn board_writing_tenant(principal: Option<&Extension<Principal>>) -> String {
    principal.map_or_else(String::new, |Extension(p)| {
        crate::routes::dashboard_access::first_tenant(p)
    })
}

/// `{name?, description?, duplicate?}` — the `POST /api/dashboard/boards`
/// body shape.
#[derive(Debug, Deserialize, Default)]
struct BoardCreateBody {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    duplicate: Option<String>,
    /// Folder to create the board in (`""`/absent = root).
    #[serde(default, rename = "folderId")]
    folder_id: Option<String>,
}

/// The signed-in caller's display name, for the `created_by` column.
///
/// Empty when nobody is attached — the AI tool surface creates boards with
/// no principal, and an empty author is the honest answer there. This is
/// recorded for display only; it grants nothing and is never read back as
/// an authorization input.
fn author_name(principal: Option<&Extension<Principal>>) -> String {
    principal.map_or_else(String::new, |Extension(p)| p.display_name.clone())
}

/// `POST /api/dashboard/boards` — create a board, or duplicate one.
///
/// # Errors
///
/// 400 on an unparseable body or a `ClickHouse`/validation failure.
pub async fn boards_create(
    State(state): State<AppState>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> ApiResult<ApiJson<Value>> {
    if let Some(Extension(p)) = principal.as_ref() {
        // BI-19 B2 (plan D8): filing a dashboard needs `edit` somewhere.
        crate::routes::dashboard_access::require_can_ever(&state, p, Level::Edit).await?;
    }
    // Fail closed: with nobody attached (the assistant's tool surface does not
    // come through here) the caller is anonymous and sees no personal space.
    // BI-19 B1 review R5: the resolved viewer, so duplicating (or filing into) a
    // dashboard or folder the caller cannot see is the same 404 as an unknown one.
    // BI-19 B2 (plan D8, D14): filing a dashboard needs `edit` on the folder it
    // goes into, and a copy needs the original to be visible.
    let scope = match principal.as_ref() {
        Some(Extension(p)) => {
            Some(crate::routes::dashboard_access::scope_for_write(&state, p).await?)
        }
        None => None,
    };
    let viewer = scope
        .as_ref()
        .map_or_else(Viewer::anonymous, |s| s.viewer.clone());
    let parsed: BoardCreateBody = if body.is_empty() {
        BoardCreateBody::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|err| ApiError::BadRequest(format!("JSON is invalid: {err}")))?
    };
    let author = author_name(principal.as_ref());
    let folder_id = parsed.folder_id.unwrap_or_default().trim().to_owned();
    // Checked first, so an unknown folder creates nothing. A personal space
    // takes only its owner's dashboards.
    crate::routes::dashboard_folders::ensure_folder_usable(&state.clickhouse, &folder_id, &viewer)
        .await?;
    if let Some(scope) = scope.as_ref() {
        // BI-19 B2 review S1: a copy named for no folder lands next to its
        // original (`store::duplicate_board`), so `edit` is asked where it will
        // be filed, not at the root. An unknown or invisible original is left
        // to the duplicate itself, which answers 404.
        let mut filed_in = folder_id.clone();
        if folder_id.is_empty()
            && let Some(dup) = parsed.duplicate.as_deref().map(str::trim)
            && !dup.is_empty()
            && dup != store::DEFAULT_BOARD_ID
            && let Some(original) = store::get_board(&state.clickhouse, dup, &viewer)
                .await
                .map_err(|err| crate::routes::dashboard_folders::classify_ch_error(&err))?
            && original.owner_id.as_deref().is_none_or(str::is_empty)
        {
            filed_in = original.folder_id.unwrap_or_default();
        }
        scope.require_on_folder(&filed_in, Level::Edit)?;
    }
    // The owner of the folder a new dashboard is filed in: it travels in the
    // first insert, so a dashboard filed in a personal space is private from
    // the moment it exists and never public in between
    // (`PR #199 review M BLOCKER 5`). An ordinary folder has no owner.
    let folder_owner = if folder_id.is_empty() {
        String::new()
    } else {
        lakehouse_bi::folders::folder_owner(&state.clickhouse, &folder_id)
            .await
            .map_err(|err| crate::routes::dashboard_folders::classify_ch_error(&err))?
    };
    let duplicated = parsed.duplicate.is_some();
    let mut board = if let Some(dup) = parsed.duplicate {
        store::duplicate_board(&state.clickhouse, &dup, &author, &viewer)
            .await
            .map_err(|err| match err {
                store::DuplicateError::Copy(cause) => {
                    crate::routes::dashboard_folders::classify_bi_error(&cause)
                }
                store::DuplicateError::CopyAndCleanup { cause, cleanup } => {
                    // The half-built copy that could not be taken back is the
                    // operator's problem: it is reported under a reference id
                    // (the raw text goes to the log, never to a response) and
                    // the caller's own error is kept
                    // (`PR #199 review O SHOULD-FIX 3`).
                    let _logged = upstream_error::report_ch(&upstream_error::DATABASE, &cleanup);
                    crate::routes::dashboard_folders::classify_bi_error(&cause)
                }
            })?
    } else {
        // SEC-96 (QA LH-ADM-18-04): a new dashboard belongs to the tenant that
        // made it, so it is invisible to every other tenant from its first row.
        let tenant = board_writing_tenant(principal.as_ref());
        store::create_board_in(
            &state.clickhouse,
            &parsed.name.unwrap_or_default(),
            &parsed.description.unwrap_or_default(),
            &author,
            &folder_id,
            &folder_owner,
            &tenant,
        )
        .await
        .map_err(|err| crate::routes::dashboard_folders::classify_bi_error(&err))?
    };
    if duplicated {
        // A copy lands next to the original and is private from its first
        // insert, so moving it into another folder is a change of place, not
        // the first time it is given an owner.
        if !folder_id.is_empty() {
            store::move_board(&state.clickhouse, &board.id, &folder_id, false)
                .await
                .map_err(|err| crate::routes::dashboard_folders::classify_bi_error(&err))?;
            board.folder_id = Some(folder_id);
        } else if board.owner_id.as_deref().is_some_and(|o| o != viewer.id()) {
            // An administrator duplicating somebody else's draft: the copy is the
            // administrator's own draft, not a second one in the other user's
            // space.
            // SEC-96: the personal space is the tenant's too, so it stays
            // visible to its owner.
            let tenant = board_writing_tenant(principal.as_ref());
            let mine = lakehouse_bi::folders::ensure_personal_folder(
                &state.clickhouse,
                viewer.id(),
                &author,
                &tenant,
            )
            .await
            .map_err(|err| crate::routes::dashboard_folders::classify_ch_error(&err))?;
            store::move_board(&state.clickhouse, &board.id, &mine.id, false)
                .await
                .map_err(|err| crate::routes::dashboard_folders::classify_bi_error(&err))?;
            board.folder_id = Some(mine.id);
            board.owner_id = Some(viewer.id().to_owned());
        }
    }
    if let Some(Extension(p)) = principal.as_ref() {
        snapshot(&state.clickhouse, &board.id, p).await;
    }
    Ok(ApiJson(json!({ "ok": true, "board": board })))
}

/// The `PUT /api/dashboard/boards` body shape.
#[derive(Debug, Deserialize, Default)]
struct BoardEditBody {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    layout: Option<LayoutMap>,
    #[serde(default)]
    filters: Option<Vec<FilterDef>>,
    /// Refused (`BI-19` part A, plan D5): public links are made, changed and
    /// ended through `/api/dashboard/public-link`. The field stays so a console
    /// opened before the upgrade gets this sentence and not a silent `ok`.
    #[serde(default)]
    public: Option<bool>,
    #[serde(default)]
    embed: Option<bool>,
    /// `SEC-12`: `true` withdraws every signed embed token issued so far
    /// for this board ("withdraw all"). `false` is refused, not ignored.
    #[serde(default, rename = "embedRevokeAll")]
    embed_revoke_all: Option<bool>,
    /// `SEC-12`: replace the sites allowed to frame this board's embed pages.
    /// An empty list means no site may frame it.
    #[serde(default, rename = "embedOrigins")]
    embed_origins: Option<Vec<String>>,
    /// Move the board to this folder (`""` = root).
    #[serde(default, rename = "folderId")]
    folder_id: Option<String>,
    /// The board's saved auto-refresh in seconds (`BI-18`·B; `0` = off).
    /// Held as a signed number so `-1` is refused with our message, not by
    /// the parser's.
    #[serde(default, rename = "refreshSeconds")]
    refresh_seconds: Option<i64>,
    /// The board's saved time grain (`BI-9`): a truncation from `minute` to
    /// `year`, or `""` to go back to each chart's own.
    #[serde(default)]
    grain: Option<String>,
    /// The parameters the board shows with their saved values (`BI-11`); an
    /// empty list shows none.
    #[serde(default)]
    params: Option<Vec<lakehouse_bi::params::BoardParam>>,
    /// The tabs of the board (`BI-18` part C); an empty list removes them. The
    /// tiles in `layout` and the ties in `filters` that the same save (or the
    /// stored board) holds must name only tabs in this list.
    #[serde(default)]
    tabs: Option<Vec<lakehouse_bi::layout::Tab>>,
    /// The order and heights of the tiles below 640 px (`BI-18` part C); an
    /// empty list goes back to the computed stacking.
    #[serde(default, rename = "phoneLayout")]
    phone_layout: Option<Vec<lakehouse_bi::layout::PhoneTile>>,
    /// The dashboard's theme (`BI-17` part A): `auto`, `light` or `dark`.
    #[serde(default)]
    theme: Option<String>,
    /// The dashboard's font (`BI-17` part A): `""` for the console's own, or
    /// one of the fonts an administrator allows in Admin > Settings.
    #[serde(default)]
    font: Option<String>,
    /// How long the board's tiles may be served from remembered results
    /// (`BI-4` part B): `{"mode": "default"|"fresh"|"minutes", "minutes"?}`.
    /// `default` clears the board's own rule. Raw JSON so a malformed rule
    /// gets [`CACHE_RULE_REFUSED`]. Not part of a version (see
    /// `store::update_board_cache`).
    #[serde(default)]
    cache: Option<Value>,
}

/// What a person is told when a board's or a chart's freshness rule is not
/// one (`BI-4` part B, feature decision 2).
pub(crate) const CACHE_RULE_REFUSED: &str = "The freshness rule must be {\"mode\": \"default\"} or {\"mode\": \"fresh\"}, or {\"mode\": \"minutes\", \"minutes\": a whole number from 1 to 1440}.";

impl BoardEditBody {
    /// The level the body needs on the dashboard (`BI-19` part B2): `manage`
    /// when it shares or moves it, else `edit`.
    fn level_needed(&self) -> Level {
        if self.embed.is_some()
            || self.embed_revoke_all.is_some()
            || self.embed_origins.is_some()
            || self.folder_id.is_some()
        {
            Level::Manage
        } else {
            Level::Edit
        }
    }

    /// Whether the body changes what a version holds (`BI-18` part C, part 2):
    /// everything but sharing, the folder and the embed state.
    fn changes_content(&self) -> bool {
        self.name.is_some()
            || self.description.is_some()
            || self.layout.is_some()
            || self.filters.is_some()
            || self.refresh_seconds.is_some()
            || self.grain.is_some()
            || self.params.is_some()
            || self.tabs.is_some()
            || self.phone_layout.is_some()
            || self.theme.is_some()
            || self.font.is_some()
    }
}

/// Whether a `PUT /api/dashboard/boards` body may be applied: it names a
/// board, and the built-in board is sent nothing but a layout.
fn board_edit_allowed(body: &BoardEditBody) -> bool {
    match body.id.as_deref() {
        None | Some("") => false,
        Some(store::DEFAULT_BOARD_ID) => {
            body.name.is_none()
                && body.description.is_none()
                && body.filters.is_none()
                && body.public.is_none()
                && body.embed.is_none()
                && body.embed_revoke_all.is_none()
                && body.embed_origins.is_none()
                && body.folder_id.is_none()
                // BI-18 part C: the built-in board is one page; duplicate it
                // for a copy that can have tabs. Its phone layout is a
                // layout, so it is accepted.
                && body.tabs.is_none()
                // BI-17 part A: a theme and a font are the dashboard's own,
                // and the built-in board is code, not a saved dashboard.
                && body.theme.is_none()
                && body.font.is_none()
                // BI-4 part B: the built-in board follows the install's rule.
                && body.cache.is_none()
        }
        Some(_) => true,
    }
}

/// A board edit's `refreshSeconds` as a checked interval (`BI-18`·B).
///
/// # Errors
///
/// 400 with our message when it is not one of
/// [`lakehouse_bi::click::REFRESH_SECONDS`] (a negative or huge number
/// included).
fn checked_refresh(raw: Option<i64>) -> Result<Option<u32>, ApiError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let seconds = u32::try_from(raw).unwrap_or(u32::MAX);
    lakehouse_bi::click::validate_refresh_seconds(seconds).map_err(ApiError::BadRequest)?;
    Ok(Some(seconds))
}

/// The tab rules of a board edit (`BI-18` part C), checked before the first
/// write so a save that would leave a tile on a missing tab, or a filter tied
/// to one, changes nothing. The tabs, tiles and filters it judges are the
/// body's where it sends them and the stored board's where it does not, so a
/// body that only deletes a tab is checked against the tiles and filters
/// already saved.
///
/// # Errors
///
/// 400 with our sentence for tabs that are not valid, a tile on a tab that does
/// not exist, or a filter tied to one; a classified error when the board
/// cannot be read.
async fn check_tab_rules(ch: &ChClient, id: &str, parsed: &BoardEditBody) -> Result<(), ApiError> {
    if let Some(tabs) = &parsed.tabs {
        lakehouse_bi::layout::validate_tabs(tabs).map_err(ApiError::BadRequest)?;
    }
    if let Some(phone) = &parsed.phone_layout {
        lakehouse_bi::layout::validate_phone_layout(phone).map_err(ApiError::BadRequest)?;
    }
    let ties = |filters: &[FilterDef]| {
        filters
            .iter()
            .any(|f| f.tabs.as_ref().is_some_and(|t| !t.is_empty()))
    };
    let layout_names_tab = parsed
        .layout
        .as_ref()
        .is_some_and(|l| l.values().any(|t| t.tab.is_some()));
    let filters_tie = parsed.filters.as_deref().is_some_and(ties);
    // A save that touches no tab, tile tab or tie needs no other row.
    if parsed.tabs.is_none() && !layout_names_tab && !filters_tie {
        return Ok(());
    }
    // The caller was checked against this board before the first read
    // (`boards_update`); the tabs and ties are judged against what is stored.
    let stored = store::get_board(ch, id, &Viewer::system())
        .await
        .map_err(|err| classify_dashboard_ch_error(&err))?;
    let tabs = match (&parsed.tabs, &stored) {
        (Some(tabs), _) => tabs.clone(),
        (None, Some(board)) => board.tabs.clone().unwrap_or_default(),
        (None, None) => Vec::new(),
    };
    let stored_layout = stored.as_ref().and_then(|b| b.layout.as_ref());
    let layout = parsed.layout.as_ref().or(stored_layout);
    if let Some(layout) = layout {
        lakehouse_bi::layout::check_layout_tabs(layout, &tabs).map_err(ApiError::BadRequest)?;
    }
    let stored_filters = stored.as_ref().and_then(|b| b.filters.as_deref());
    let filters = parsed
        .filters
        .as_deref()
        .or(stored_filters)
        .unwrap_or_default();
    lakehouse_bi::layout::check_filter_ties(filters, &tabs).map_err(ApiError::BadRequest)?;
    Ok(())
}

/// The theme and the font of a board edit (`BI-17` part A, D6), checked before
/// the first write: the theme is one of the three, and the font is one the
/// administrator allows (Admin > Settings), so a font removed from the list
/// cannot be chosen again. An empty font (the console's own) is always
/// allowed.
///
/// # Errors
///
/// 400 with our sentence; a classified error when the settings cannot be read.
async fn check_theme_and_font(state: &AppState, parsed: &BoardEditBody) -> Result<(), ApiError> {
    if let Some(theme) = &parsed.theme
        && !store::BOARD_THEMES.contains(&theme.as_str())
    {
        return Err(ApiError::BadRequest(
            "theme must be auto, light or dark.".to_owned(),
        ));
    }
    let Some(font) = parsed.font.as_deref().filter(|f| !f.is_empty()) else {
        return Ok(());
    };
    let allowed = crate::routes::settings::format_settings(state).await?.fonts;
    if allowed.iter().any(|f| f == font) {
        Ok(())
    } else {
        Err(ApiError::BadRequest(
            "That font is not one an administrator allows for dashboards.".to_owned(),
        ))
    }
}

/// The board edit's freshness rule (`BI-4` part B), `None` when the body does
/// not send one.
///
/// # Errors
///
/// 400 with [`CACHE_RULE_REFUSED`] (a fixed sentence; the rule is the caller's
/// own text) when the value is not a rule or its minutes are out of range.
fn checked_cache_rule(
    parsed: &BoardEditBody,
) -> Result<Option<lakehouse_bi::cache_rule::CacheRule>, ApiError> {
    parsed
        .cache
        .as_ref()
        .map(|raw| {
            serde_json::from_value(raw.clone())
                .map_err(|_| ApiError::BadRequest(CACHE_RULE_REFUSED.to_owned()))
        })
        .transpose()
}

/// The error of a board write: a board that is not there any more (deleted
/// while the edit was on its way) is refused with its own sentence, and the
/// store's failure keeps the mapping the write had before
/// (`PR #199 review M SHOULD-FIX BI-18 3`).
fn board_write_error(err: &store::BiError) -> ApiError {
    match err {
        store::BiError::Validation(msg) => ApiError::BadRequest(msg.clone()),
        store::BiError::Clickhouse(err) => upstream_error::ch_error_as(
            &upstream_error::DATABASE,
            err,
            upstream_error::FailedAs::BadRequest,
        ),
    }
}

/// The tabs and the phone layout of a board edit (`BI-18` part C), both
/// already checked by [`check_tab_rules`].
async fn save_tabs_and_phone_layout(
    ch: &ChClient,
    id: &str,
    parsed: &BoardEditBody,
) -> Result<(), ApiError> {
    if let Some(tabs) = &parsed.tabs {
        store::update_board_tabs(ch, id, tabs)
            .await
            .map_err(|err| crate::routes::dashboard_folders::classify_bi_error(&err))?;
    }
    if let Some(phone) = &parsed.phone_layout {
        store::update_board_phone_layout(ch, id, phone)
            .await
            .map_err(|err| crate::routes::dashboard_folders::classify_bi_error(&err))?;
    }
    // BI-17 part A: the theme and font ride with the other presentation saves.
    if parsed.theme.is_some() || parsed.font.is_some() {
        store::update_board_theme(ch, id, parsed.theme.as_deref(), parsed.font.as_deref())
            .await
            .map_err(|err| crate::routes::dashboard_folders::classify_bi_error(&err))?;
    }
    // BI-4 part B: the freshness rule, already parsed by `checked_cache_rule`.
    if let Some(rule) = checked_cache_rule(parsed)? {
        store::update_board_cache(ch, id, rule)
            .await
            .map_err(|err| crate::routes::dashboard_folders::classify_bi_error(&err))?;
    }
    Ok(())
}

/// The `SEC-12` part of [`boards_update`]: withdraw every embed token of the
/// board, and/or replace the sites allowed to frame it. Both need
/// `dashboard:write`, like the rest of that route (`POLICY_TABLE`). Returns
/// the keys to add to the response. Split out of `boards_update` when the
/// filter validation of `BI-18` and this met in one function and took it
/// over the line limit.
///
/// # Errors
///
/// 400 for `embedRevokeAll: false` (withdrawing cannot be undone) and for a
/// site the store refuses; a classified error when the write fails.
async fn apply_embed_access(
    ch: &ChClient,
    id: &str,
    parsed: &BoardEditBody,
) -> Result<Map<String, Value>, ApiError> {
    let mut embed_access = Map::new();
    match parsed.embed_revoke_all {
        Some(true) => {
            let now = crate::routes::embed::now_seconds(lakehouse_embed::unix_now());
            let revoked_before = store::revoke_all_embed_tokens(ch, id, now)
                .await
                .map_err(|err| crate::routes::dashboard_folders::classify_bi_error(&err))?;
            embed_access.insert("embedRevokedBefore".to_owned(), json!(revoked_before));
        }
        Some(false) => {
            return Err(ApiError::BadRequest(
                "embedRevokeAll can only be true: withdrawing cannot be undone.".to_owned(),
            ));
        }
        None => {}
    }
    if let Some(origins) = &parsed.embed_origins {
        let stored = store::set_board_embed_origins(ch, id, origins)
            .await
            .map_err(|err| crate::routes::dashboard_folders::classify_bi_error(&err))?;
        embed_access.insert("embedOrigins".to_owned(), json!(stored));
    }
    Ok(embed_access)
}

/// The saved grain (`BI-9`) and shown parameters (`BI-11`) of a board edit,
/// both already checked.
async fn save_grain_and_params(
    ch: &ChClient,
    id: &str,
    grain: Option<&str>,
    params: Option<&[lakehouse_bi::params::BoardParam]>,
) -> Result<(), ApiError> {
    if let Some(grain) = grain {
        store::update_board_grain(ch, id, grain.trim())
            .await
            .map_err(|err| crate::routes::dashboard_folders::classify_bi_error(&err))?;
    }
    if let Some(wanted) = params {
        store::update_board_params(ch, id, wanted)
            .await
            .map_err(|err| crate::routes::dashboard_folders::classify_bi_error(&err))?;
    }
    Ok(())
}

/// File board `id` in `folder_id` (`""` = the root), if `viewer` may use that
/// folder: another user's personal space is refused (`BI-18` part C, part 2).
async fn file_in_folder(
    state: &AppState,
    id: &str,
    folder_id: &str,
    viewer: &Viewer,
) -> Result<(), ApiError> {
    let ch = &state.clickhouse;
    crate::routes::dashboard_folders::ensure_folder_usable(ch, folder_id, viewer).await?;
    // BI-19 part A (plan D5): the link is in Postgres now, so the rule "a shared
    // dashboard cannot go into the personal space" asks there.
    let has_link = crate::routes::public_links::has_link(state, id).await?;
    store::move_board(ch, id, folder_id, has_link)
        .await
        .map_err(|err| crate::routes::dashboard_folders::classify_bi_error(&err))
}

/// `PUT /api/dashboard/boards` — rename/relayout/re-filter/embed a
/// board.
///
/// The built-in `"default"` board accepts a layout only: it has no name,
/// filters, share link or embed of its own to change.
///
/// # Errors
///
/// 400 when `id` is missing, when `"default"` is sent anything but a
/// layout, or on a validation/`ClickHouse` failure.
pub async fn boards_update(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<ApiJson<Value>> {
    boards_update_with_headers(state, principal, &headers, body, SavedBy::Person).await
}

/// Who a board save is for (`PR #748 review BLOCKER 1`). A person's save is
/// recorded as the person's own change. The assistant's tools save as the person
/// they act for, and their version is labelled as the assistant's change, so
/// `undo_last_change` can take it back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SavedBy {
    Person,
    Assistant,
}

/// [`boards_update`] for a save made by `saved_by`: the same checks and writes,
/// with the version it records labelled for the assistant when it is one.
///
/// # Errors
///
/// As [`boards_update`].
pub(crate) async fn boards_update_saved_by(
    state: AppState,
    principal: Principal,
    body: Bytes,
    saved_by: SavedBy,
) -> ApiResult<ApiJson<Value>> {
    boards_update_with_headers(state, principal, &HeaderMap::new(), body, saved_by).await
}

#[allow(
    clippy::too_many_lines,
    reason = "one ordered pipeline (check everything, then write, then snapshot); the \
              BI-17 theme check and SEC-90 embed coverage guard stay inline so a refused \
              save never leaves a board half-edited"
)]
async fn boards_update_with_headers(
    state: AppState,
    principal: Principal,
    headers: &HeaderMap,
    body: Bytes,
    saved_by: SavedBy,
) -> ApiResult<ApiJson<Value>> {
    // BI-19 B2 (plan D8): a caller who holds less than `edit` everywhere is
    // refused first, whatever the request says.
    crate::routes::dashboard_access::require_can_ever(&state, &principal, Level::Edit).await?;
    let parsed: BoardEditBody = if body.is_empty() {
        BoardEditBody::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|err| ApiError::BadRequest(format!("JSON is invalid: {err}")))?
    };
    if !board_edit_allowed(&parsed) {
        return Err(ApiError::BadRequest("invalid dashboard".to_owned()).into());
    }
    if parsed.public.is_some() {
        // BI-19 part A (plan D5): a save no longer touches a public link, so a
        // body that still asks for one must not look as if it worked.
        return Err(ApiError::BadRequest(
            "Public links are made from Share, with an expiry. Reload the page.".to_owned(),
        )
        .into());
    }
    let id = parsed.id.clone().unwrap_or_default();
    let ch = &state.clickhouse;
    // BI-18 part C, part 2: only a live board the caller may see can be
    // edited. Without this a layout save for a deleted board would write a
    // blank live row over its trash entry, and an edit by id could reach
    // another user's draft.
    // BI-19 B1 review R5: the resolved viewer, so a restricted dashboard is a 404.
    let scope = crate::routes::dashboard_access::scope_for_write(&state, &principal).await?;
    let viewer = scope.viewer.clone();
    if id != store::DEFAULT_BOARD_ID {
        require_board(ch, &id, &viewer).await?;
    }
    // BI-19 B2 (plan D8): `edit` for the content; sharing the dashboard (embed
    // state, the sites that may frame it, withdrawing tokens) and moving it
    // change who can reach it, so they need `manage` (feature B1, B7). The place
    // it moves to needs `edit`, as any filing does.
    let current_board = crate::routes::dashboard_access::require_board_level(
        &state,
        &scope,
        &id,
        parsed.level_needed(),
    )
    .await?;
    // SEC-90 / SEC-111 (LH-GOV-6-02): signed embeds read as `Dashboard Viewer`.
    // Turning embedding ON (`embed: true`) and editing the sites allowed to
    // frame an embed that is already on both publish `Dashboard Viewer` data,
    // so they are refused BEFORE any write when the caller's own live view is
    // narrower (table restrictions, column masks, row filters, or tenant
    // reach). Turning embedding OFF (`embed: false`) narrows access and stays
    // permitted for any `manage` holder.
    let embed_enabled = current_board
        .as_ref()
        .is_some_and(|board| board.embed_enabled == Some(true));
    let publishes_embed = parsed.embed == Some(true)
        || (parsed.embed_origins.is_some() && embed_enabled && parsed.embed != Some(false));
    if publishes_embed
        && let crate::dashboard_visibility::EmbedPublisherCoverage::Refused(reason) =
            crate::dashboard_visibility::publisher_covers_embed_viewer(
                &state, &principal, headers, &id,
            )
            .await?
    {
        return Err(ApiError::PermissionDenied(reason.to_owned()).into());
    }
    if let Some(folder_id) = &parsed.folder_id {
        scope.require_on_folder(folder_id.trim(), Level::Edit)?;
    }
    // Before the first write, so a bad filter list does not leave a board
    // half-edited (BI-18).
    if let Some(filters) = &parsed.filters {
        validate_filters(filters).map_err(ApiError::BadRequest)?;
    }
    check_tab_rules(ch, &id, &parsed).await?;
    check_theme_and_font(&state, &parsed).await?;
    // Before the first write, like the checks above: a bad rule changes nothing.
    checked_cache_rule(&parsed)?;
    let refresh = checked_refresh(parsed.refresh_seconds)?;
    let checked_params =
        crate::routes::params::check_board_params_opt(ch, parsed.params.as_deref()).await?;
    if let Some(grain) = &parsed.grain
        && !grain.trim().is_empty()
    {
        parse_grain_param(Some(grain))?;
    }
    if let Some(name) = &parsed.name {
        store::rename_board(ch, &id, name)
            .await
            .map_err(|err| crate::routes::dashboard_folders::classify_bi_error(&err))?;
    }
    if let Some(description) = &parsed.description {
        store::describe_board(ch, &id, description)
            .await
            .map_err(|err| crate::routes::dashboard_folders::classify_bi_error(&err))?;
    }
    if let Some(layout) = &parsed.layout {
        store::update_board_layout(ch, &id, layout)
            .await
            .map_err(|err| board_write_error(&err))?;
    }
    if let Some(seconds) = refresh {
        store::update_board_refresh(ch, &id, seconds)
            .await
            .map_err(|err| crate::routes::dashboard_folders::classify_bi_error(&err))?;
    }
    save_grain_and_params(ch, &id, parsed.grain.as_deref(), checked_params.as_deref()).await?;
    save_tabs_and_phone_layout(ch, &id, &parsed).await?;
    if let Some(filters) = &parsed.filters {
        // BI-18 review round 1: a save cleans the row of filters that filter
        // nothing. Not rejected (an older console still sends them) and not
        // rewritten on read.
        let filters = without_inert(filters);
        store::update_board_filters(ch, &id, &filters)
            .await
            .map_err(|err| board_write_error(&err))?;
    }
    if let Some(folder_id) = &parsed.folder_id {
        file_in_folder(&state, &id, folder_id.trim(), &viewer).await?;
    }
    // BI-18 part C, part 2: one version per request that changed the content.
    let changes_content = parsed.changes_content();
    if changes_content {
        match saved_by {
            // PR #748 review BLOCKER 1: the assistant's save is labelled as its
            // change, so the history can tell it from a person's edit.
            SavedBy::Person => snapshot(ch, &id, &principal).await,
            SavedBy::Assistant => snapshot_as(ch, &id, Some(&principal)).await,
        }
    }
    // SEC-12. Merged into whichever response below is returned, so a body
    // that also sets `embed` still reports them.
    let embed_access = apply_embed_access(ch, &id, &parsed).await?;
    let with_embed_access = |mut body: Value| {
        if let Some(map) = body.as_object_mut() {
            map.extend(embed_access.clone());
        }
        body
    };
    if let Some(embed) = parsed.embed {
        let enabled = store::set_board_embed(ch, &id, embed)
            .await
            .map_err(|err| crate::routes::dashboard_folders::classify_bi_error(&err))?;
        return Ok(ApiJson(with_embed_access(
            json!({ "ok": true, "embedEnabled": enabled }),
        )));
    }
    Ok(ApiJson(with_embed_access(json!({ "ok": true }))))
}

/// The settings of an imported dashboard file (`BI-19` part D, plan D14), as
/// [`apply_imported_content`] takes them.
pub(crate) struct ImportedContent {
    pub filters: Vec<FilterDef>,
    pub tabs: Vec<lakehouse_bi::layout::Tab>,
    pub layout: LayoutMap,
    pub phone_layout: Vec<lakehouse_bi::layout::PhoneTile>,
    pub params: Vec<lakehouse_bi::params::BoardParam>,
    pub grain: Option<String>,
    pub refresh_seconds: Option<u32>,
    pub theme: Option<String>,
    pub font: Option<String>,
}

/// Save an imported file's settings on a board the importer just made, through
/// the same checks and writes as `PUT /api/dashboard/boards` (tab rules, filter
/// ties, theme and font allowed by the administrator, refresh interval, saved
/// parameters, grain), so a file cannot save what the editor could not.
///
/// # Errors
///
/// 400 with the editor's own sentence for the first check that fails, before
/// that check's write; the caller takes the half-made board back.
pub(crate) async fn apply_imported_content(
    state: &AppState,
    board: &str,
    content: ImportedContent,
) -> Result<(), ApiError> {
    let ch = &state.clickhouse;
    let parsed = BoardEditBody {
        id: Some(board.to_owned()),
        layout: Some(content.layout),
        filters: Some(content.filters),
        refresh_seconds: content.refresh_seconds.map(i64::from),
        grain: content.grain,
        params: Some(content.params),
        tabs: Some(content.tabs),
        phone_layout: Some(content.phone_layout),
        theme: content.theme,
        font: content.font,
        ..BoardEditBody::default()
    };
    if let Some(filters) = &parsed.filters {
        validate_filters(filters).map_err(ApiError::BadRequest)?;
    }
    check_tab_rules(ch, board, &parsed).await?;
    check_theme_and_font(state, &parsed).await?;
    let refresh = checked_refresh(parsed.refresh_seconds)?;
    let checked_params =
        crate::routes::params::check_board_params_opt(ch, parsed.params.as_deref()).await?;
    if let Some(grain) = &parsed.grain
        && !grain.trim().is_empty()
    {
        parse_grain_param(Some(grain))?;
    }
    if let Some(layout) = &parsed.layout {
        store::update_board_layout(ch, board, layout)
            .await
            .map_err(|err| board_write_error(&err))?;
    }
    if let Some(seconds) = refresh {
        store::update_board_refresh(ch, board, seconds)
            .await
            .map_err(|err| crate::routes::dashboard_folders::classify_bi_error(&err))?;
    }
    save_grain_and_params(
        ch,
        board,
        parsed.grain.as_deref(),
        checked_params.as_deref(),
    )
    .await?;
    save_tabs_and_phone_layout(ch, board, &parsed).await?;
    if let Some(filters) = &parsed.filters {
        let filters = without_inert(filters);
        store::update_board_filters(ch, board, &filters)
            .await
            .map_err(|err| board_write_error(&err))?;
    }
    Ok(())
}

/// `DELETE /api/dashboard/boards?id=` — delete a board and its charts.
///
/// # Errors
///
/// 400 when `id` is missing/`"default"`; 500 on a `ClickHouse` failure.
pub async fn boards_delete(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Query(q): Query<IdQuery>,
) -> ApiResult<ApiJson<Value>> {
    // BI-19 B2 (plan D8): a caller who holds less than `manage` everywhere is
    // refused first, whatever the request says.
    crate::routes::dashboard_access::require_can_ever(&state, &principal, Level::Manage).await?;
    let id = q.id.unwrap_or_default();
    if id.is_empty() || id == store::DEFAULT_BOARD_ID {
        return Err(ApiError::BadRequest("invalid dashboard".to_owned()).into());
    }
    // BI-18 part C, part 2: deleting moves to the trash, and only a board the
    // caller may see can be deleted. An unknown, already deleted or private
    // board is "not found" alike.
    // BI-19 B1 review R5: the resolved viewer, so a restricted dashboard is a 404.
    let scope = crate::routes::dashboard_access::scope_for_write(&state, &principal).await?;
    require_board(&state.clickhouse, &id, &scope.viewer).await?;
    // BI-19 B2 (plan D8): deleting is `manage` (feature B1).
    crate::routes::dashboard_access::require_board_level(&state, &scope, &id, Level::Manage)
        .await?;
    store::delete_board(&state.clickhouse, &id, &principal.display_name)
        .await
        .map_err(|err| {
            upstream_error::ch_error_as(
                &upstream_error::DATABASE,
                &err,
                upstream_error::FailedAs::Internal,
            )
        })?;
    Ok(ApiJson(json!({ "ok": true })))
}

// ── /api/dashboard/fields ───────────────────────────────────────────────

/// Query parameters for `GET /api/dashboard/fields`.
#[derive(Debug, Deserialize)]
pub struct FieldsQuery {
    #[serde(default)]
    mart: Option<String>,
    /// A dashboard SQL source id; answers with its probed columns instead
    /// of a mart's.
    #[serde(default)]
    source: Option<String>,
    /// `BI-7`: with `mart`, a JSON list of joins; answers with the columns of
    /// the flat relation they make (the mart's own, and each joined table's as
    /// `table__column`).
    #[serde(default)]
    joins: Option<String>,
}

/// `GET /api/dashboard/fields` — mart list, or one mart's columns split
/// into dimensions/measures.
///
/// # Shared catalog names (SEC-58)
///
/// The mart list and every mart's columns come from `serving` tables of the
/// deployment's single shared catalog. `SEC-20`/`SEC-50` gate ROWS; the names
/// of those tables and columns are gated here by the exact
/// [`crate::routes::catalog::catalog_tenant_refusal`] check the catalog uses.
/// A caller whose tenant does not own the shared catalog gets the empty mart
/// list (the shape `fields_body(…, None)` returns) or, when it names a mart,
/// the same `404` a hidden mart answers — so neither a name nor the existence
/// of a mart is confirmed. The `?source=` branch reads a saved SQL source, not
/// shared catalog metadata: it is scoped by `viewer_for` (folder ACL and the
/// GOV-17 hidden-source resolver), so it keeps its existing behaviour.
pub async fn fields(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Query(q): Query<FieldsQuery>,
) -> Response {
    // BI-19 part B1 (plan D8): the router floor is "signed in"; somebody with
    // neither `dashboard:read` nor a rule is refused here.
    if let Err(err) = require_entitled(&state, &principal).await {
        return crate::error::ApiRejection(err).into_response();
    }
    // SEC-58: decide this once, before any `system.tables`/`system.columns`
    // read behind the mart branches. An error is returned unchanged (fail
    // closed: an invalid `X-Tenant` or a store failure is never softened).
    let catalog_refusal =
        match crate::routes::catalog::catalog_tenant_refusal(&state, &principal, &headers).await {
            Ok(refusal) => refusal,
            Err(err) => return crate::error::ApiRejection(err).into_response(),
        };
    // `GOV-7` D6: which tables the caller's roles hide, asked once per
    // request and applied to every list and detail below.
    let access = match crate::routes::catalog::table_access_for(&state, &principal).await {
        Ok(access) => access,
        Err(err) => return crate::error::ApiRejection(err).into_response(),
    };
    if let Some(id) = q.source.as_deref() {
        // BI-19 B2 review S4: the columns of a source in a folder the caller
        // cannot see are not theirs to read either.
        let viewer = match viewer_for(&state, &principal).await {
            Ok(viewer) => viewer,
            Err(err) => return crate::error::ApiRejection(err).into_response(),
        };
        return match source_fields_body(&state.clickhouse, &viewer, id).await {
            Ok(body) => (StatusCode::OK, ApiJson(body)).into_response(),
            Err(err) => crate::error::ApiRejection(err).into_response(),
        };
    }
    // SEC-58: a caller that does not own the shared catalog learns none of
    // its names. The unqualified list is the empty list the builder already
    // handles; a named mart (with or without joins) is the GOV-7 404, so an
    // outsider cannot confirm the mart exists either.
    if catalog_refusal.is_some() {
        return match q.mart.as_deref() {
            None => (StatusCode::OK, ApiJson(json!({ "marts": [] }))).into_response(),
            Some(mart) => crate::error::ApiRejection(mart_not_found(mart)).into_response(),
        };
    }
    if let (Some(mart), Some(raw)) = (
        q.mart.as_deref(),
        q.joins.as_deref().map(str::trim).filter(|j| !j.is_empty()),
    ) {
        return match joined_fields_body(&state.clickhouse, &access, mart, raw).await {
            Ok(body) => (StatusCode::OK, ApiJson(body)).into_response(),
            Err(rejection) => crate::error::ApiRejection(rejection).into_response(),
        };
    }
    if let Some(mart) = q.mart.as_deref()
        && !access.allows_key(&serving_key(mart))
    {
        return crate::error::ApiRejection(mart_not_found(mart)).into_response();
    }
    match fields_body(&state.clickhouse, q.mart.as_deref()).await {
        Ok(mut body) => {
            retain_visible_marts(&access, &mut body);
            if q.mart.is_none() {
                // `GOV-29`: `serving`'s `total_rows` is the physical table's
                // count, before any row-filter policy; a filtered caller
                // must not learn how many rows are hidden from them.
                let row_filters =
                    crate::routes::catalog::RowFilterGuard::for_principal(&state, &principal).await;
                withhold_row_filtered_mart_rows(&row_filters, &mut body);
                // PR #106 review R1 BLOCKER 2, SHOULD-FIX DATA-12 2: the
                // tenant gate above already proved `catalog_refusal` is
                // `None`, so decoration is safe without a second read.
                mark_marts(&state, &mut body).await;
            }
            (StatusCode::OK, ApiJson(body)).into_response()
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            ApiJson(upstream_error::report_ch(&upstream_error::DATABASE, &err).to_json()),
        )
            .into_response(),
    }
}

/// `DATA-12` part 3: puts each mart's certified or deprecated mark on the
/// mart list the chart builder's picker reads, from the same annotation
/// fields the catalog shows (`catalog::insert_certification_fields`), so the
/// picker can mark a mart and warn when a deprecated one is chosen. A mart's
/// catalog id is `serving.<name>`; an unmarked mart gains no key. One batch
/// read for the whole list.
async fn mark_marts(state: &AppState, body: &mut Value) {
    let Some(marts) = body.get_mut("marts").and_then(Value::as_array_mut) else {
        return;
    };
    // `DATA-12` task 10 moved the merge itself to
    // `catalog::apply_serving_certification`: the assistant's
    // `describe_mart` marks its marts the same way, so the guard, the id
    // convention and the field shape have one owner instead of two.
    crate::routes::catalog::apply_serving_certification(state, marts, "name").await;
}

/// The joins of a mart relation, parsed, with every table the caller's roles
/// hide refused as the unknown mart (`GOV-7` D6) — the one place `/fields` and
/// `/values` parse `joins` and check the tables (`QA LH-BI-6-01` review round
/// 1, R10: both had a copy, and `/values` parsed the same text twice).
///
/// # Errors
///
/// 400 for text that is not a JSON list of joins; 404 for the mart or a
/// joined table the caller's roles hide.
fn checked_joins(
    access: &crate::table_access::TableAccess,
    mart: &str,
    raw: Option<&str>,
) -> Result<Vec<lakehouse_bi::joins::JoinSpec>, ApiError> {
    let joins: Vec<lakehouse_bi::joins::JoinSpec> =
        match raw.map(str::trim).filter(|text| !text.is_empty()) {
            Some(text) => serde_json::from_str(text)
                .map_err(|_| ApiError::BadRequest("joins is invalid".to_owned()))?,
            None => Vec::new(),
        };
    for table in std::iter::once(mart).chain(joins.iter().map(|j| j.mart.as_str())) {
        if !access.allows_key(&serving_key(table)) {
            return Err(mart_not_found(table));
        }
    }
    Ok(joins)
}

/// `?joins=` branch of [`fields`] (`BI-7`): the columns of the flat relation a
/// mart and its joins make, with their types, split like a mart's own. Schema
/// metadata only, exactly like the mart's own answer: it names the same
/// tables and columns `?mart=` lists for any caller who can read dashboards,
/// and reads no row. The sentence for a join that does not check out is ours
/// (built from names in the request and the schema), never the database's.
async fn joined_fields_body(
    ch: &ChClient,
    access: &crate::table_access::TableAccess,
    mart: &str,
    raw: &str,
) -> Result<Value, ApiError> {
    let joins = checked_joins(access, mart, Some(raw))?;
    let base = strip_non_ident(mart.strip_prefix("serving.").unwrap_or(mart));
    let ident = lakehouse_core::ident::Ident::new(base.clone())
        .map_err(|_| ApiError::BadRequest("invalid mart".to_owned()))?;
    let (types, all) = tables_schema(
        ch,
        std::iter::once(base.as_str()).chain(
            joins
                .iter()
                .map(|j| j.mart.strip_prefix("serving.").unwrap_or(&j.mart)),
        ),
    )
    .await?;
    let planned =
        lakehouse_bi::joins::chart_relation(&ident, &joins, &all).map_err(ApiError::BadRequest)?;
    let mut dimensions = Vec::new();
    let mut measures = Vec::new();
    let mut columns_out = Vec::new();
    // The base table's columns in the table's own order, then each joined
    // table's in the order of the joins.
    let mut names: Vec<&String> = planned.cols.keys().collect();
    names.sort_by_key(|n| {
        let (table, column) = planned.origins.get(*n).cloned().unwrap_or_default();
        (
            table != base,
            types
                .get(&(table, column))
                .map_or(usize::MAX, |(position, _)| *position),
            (*n).clone(),
        )
    });
    for name in names {
        let ty = planned
            .origins
            .get(name)
            .and_then(|o| types.get(o))
            .map_or("", |(_, ty)| ty.as_str());
        if is_numeric_type(ty) {
            measures.push(name.clone());
        } else {
            dimensions.push(name.clone());
        }
        columns_out.push(json!({ "name": name, "type": ty }));
    }
    // BI-7: a calculated field belongs to the base table; joined columns are
    // not offered to a formula.
    let calculated =
        lakehouse_bi::fields::list_fields_for(ch, lakehouse_bi::fields::SourceKind::Mart, &base)
            .await
            .map_err(|failure| classify_dashboard_ch_error(&failure))?;
    let hierarchies = hierarchies_of(ch, lakehouse_bi::fields::SourceKind::Mart, &base).await;
    Ok(json!({
        "mart": base,
        "dimensions": dimensions,
        "measures": measures,
        "columns": columns_out,
        "calculated": calculated,
        "hierarchies": hierarchies,
        "joined": planned.joined,
        "joins": joins,
    }))
}

/// The name, position and type of every column of the given tables of the
/// serving layer (`(table, column)` to `(position, type)`), and their columns
/// by kind for [`lakehouse_bi::joins::plan`]. Schema metadata only.
async fn tables_schema<'a>(
    ch: &ChClient,
    tables: impl Iterator<Item = &'a str>,
) -> Result<
    (
        HashMap<(String, String), (usize, String)>,
        HashMap<String, RelationColumns>,
    ),
    ApiError,
> {
    use lakehouse_core::ident::SqlLiteral;
    let names: Vec<String> = tables
        .map(|t| SqlLiteral::from(strip_non_ident(t)).to_string())
        .collect();
    let sql = format!(
        "SELECT table, name, type, position FROM system.columns WHERE database='serving' AND table IN ({}) ORDER BY position",
        names.join(",")
    );
    let rows = ch
        .rows(&sql, None)
        .await
        .map_err(|failure| classify_dashboard_ch_error(&failure))?;
    let mut types = HashMap::new();
    let mut kinds: HashMap<String, RelationColumns> = HashMap::new();
    for r in &rows {
        let table = r.get("table").and_then(Value::as_str).unwrap_or("");
        let name = r.get("name").and_then(Value::as_str).unwrap_or("");
        let ty = r.get("type").and_then(Value::as_str).unwrap_or("");
        let position = r
            .get("position")
            .and_then(|p| {
                p.as_u64()
                    .or_else(|| p.as_str().and_then(|t| t.parse().ok()))
            })
            .and_then(|p| usize::try_from(p).ok())
            .unwrap_or(usize::MAX);
        types.insert(
            (table.to_owned(), name.to_owned()),
            (position, ty.to_owned()),
        );
        kinds
            .entry(table.to_owned())
            .or_default()
            .insert(name.to_owned(), ColumnKind::from_clickhouse_type(ty));
    }
    Ok((types, kinds))
}

/// `?source=` branch of [`fields`]: the SQL source's columns, split the same
/// way a mart's are. New shape (no parity corpus); errors are classified,
/// never `ClickHouse` text.
async fn source_fields_body(ch: &ChClient, viewer: &Viewer, id: &str) -> Result<Value, ApiError> {
    let source = lakehouse_bi::sources::get_source(ch, id.trim())
        .await
        .map_err(|err| classify_dashboard_ch_error(&err))?
        .filter(|s| crate::routes::dashboard_sources::source_visible(viewer, s))
        .ok_or_else(|| ApiError::NotFound(format!("SQL source '{}' not found.", id.trim())))?;
    let mut dimensions = Vec::new();
    let mut measures = Vec::new();
    for c in &source.columns {
        if is_numeric_type(&c.ty) {
            measures.push(c.name.clone());
        } else {
            dimensions.push(c.name.clone());
        }
    }
    // BI-8: the source's calculated fields, listed apart from its columns so
    // nothing that reads `dimensions` or `measures` meets a name it cannot
    // find in the source; the builder's pickers merge them with a mark.
    let calculated = lakehouse_bi::fields::list_fields_for(
        ch,
        lakehouse_bi::fields::SourceKind::SqlSource,
        &source.id,
    )
    .await
    .map_err(|err| classify_dashboard_ch_error(&err))?;
    let hierarchies =
        hierarchies_of(ch, lakehouse_bi::fields::SourceKind::SqlSource, &source.id).await;
    Ok(json!({
        "source": source.id,
        "title": source.title,
        "dimensions": dimensions,
        "measures": measures,
        "columns": source.columns,
        "calculated": calculated,
        "hierarchies": hierarchies,
    }))
}

/// Schema metadata only — mart names, column names/types, row counts from
/// `system.tables`/`system.columns`, never row values — so no policy
/// rewrite: governance here masks and filters DATA, and the builder needs
/// the column list to exist at all. (`/values`, which reads data, is
/// rewritten.)
///
/// QA `LH-DATA-1-03` (`DATA-70`): a `View` is not a mart — it stores no rows
/// of its own, cannot be published, and used to appear in the publish
/// overview (and the chart builder's picker) as a table with 0 rows. A
/// `MaterializedView` stays: `catalog::gold_catalog_row` treats only
/// `engine == "View"` as a view, and a materialized view holds its own
/// parts, so it is a publishable mart.
async fn fields_body(
    ch: &ChClient,
    mart: Option<&str>,
) -> Result<Value, lakehouse_clickhouse::ChError> {
    let Some(mart) = mart else {
        let rows = ch
            .rows(
                "SELECT name, toString(total_rows) AS total_rows FROM system.tables \
                 WHERE database='serving' AND name NOT LIKE '%\\_baru' AND engine != 'View' \
                 ORDER BY name",
                None,
            )
            .await?;
        let marts: Vec<Value> = rows
            .iter()
            .map(|r| {
                let name = r.get("name").and_then(Value::as_str).unwrap_or("");
                let rows_n: i64 = r
                    .get("total_rows")
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                json!({ "name": name, "rows": rows_n })
            })
            .collect();
        return Ok(json!({ "marts": marts }));
    };

    let safe = strip_non_ident(mart);
    let sql = format!(
        "SELECT name, type FROM system.columns WHERE database='serving' AND table='{safe}' \
         ORDER BY position"
    );
    let cols = ch.rows(&sql, None).await?;
    let mut dimensions = Vec::new();
    let mut measures = Vec::new();
    let mut columns_out = Vec::new();
    for c in &cols {
        let name = c.get("name").and_then(Value::as_str).unwrap_or("");
        let ty = c.get("type").and_then(Value::as_str).unwrap_or("");
        if is_numeric_type(ty) {
            measures.push(name.to_owned());
        } else {
            dimensions.push(name.to_owned());
        }
        columns_out.push(json!({ "name": name, "type": ty }));
    }
    // BI-8: the mart's calculated fields; see `source_fields_body`.
    let calculated =
        lakehouse_bi::fields::list_fields_for(ch, lakehouse_bi::fields::SourceKind::Mart, &safe)
            .await?;
    let hierarchies = hierarchies_of(ch, lakehouse_bi::fields::SourceKind::Mart, &safe).await;
    Ok(json!({
        "mart": safe,
        "dimensions": dimensions,
        "measures": measures,
        "columns": columns_out,
        "calculated": calculated,
        "hierarchies": hierarchies,
    }))
}

/// `BI-10`: a source's hierarchies for the `fields` responses. An optional
/// lookup: when it fails the list is empty and the failure is logged, because
/// a hierarchy is a convenience and must not take the builder down with it.
async fn hierarchies_of(
    ch: &ChClient,
    kind: lakehouse_bi::fields::SourceKind,
    id: &str,
) -> Vec<lakehouse_bi::hierarchies::HierarchyDef> {
    match lakehouse_bi::hierarchies::list_for(ch, kind, id).await {
        Ok(found) => found,
        Err(err) => {
            let _reference = upstream_error::report_ch(&upstream_error::DATABASE, &err);
            Vec::new()
        }
    }
}

// ── /api/dashboard/join-suggestions (BI-7) ───────────────────────────────

/// Query parameters for `GET /api/dashboard/join-suggestions`.
#[derive(Debug, Deserialize)]
pub struct JoinSuggestionsQuery {
    #[serde(default)]
    left: Option<String>,
    #[serde(default)]
    right: Option<String>,
}

/// `GET /api/dashboard/join-suggestions?left=<mart>&right=<mart>` — candidate
/// column pairs for joining two tables of the serving layer, best first
/// (`BI-7`): both in the tables' sorting keys with the same name and a
/// compatible kind, then the same name and a compatible kind, then the same
/// name. Answers also whether the suggested right-hand columns cover the right
/// table's sorting key (the console warns that rows may multiply when they do
/// not).
///
/// Schema metadata only, from `system.columns`: the names, kinds and sorting
/// keys of tables whose columns `GET /api/dashboard/fields` lists to the same
/// callers, so the route tells a caller nothing the fields route does not. It
/// reads no row and so takes no role rewrite. A table that does not exist is a
/// 404 with our sentence.
///
/// # Errors
///
/// 400 for a missing or malformed table name; 404 for a table the serving layer
/// does not have; the database's failure is classified, never forwarded.
pub async fn join_suggestions(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Query(q): Query<JoinSuggestionsQuery>,
) -> Response {
    // BI-19 B2 (plan D8): "signed in" at the router; a person with neither
    // `dashboard:read` nor a rule is refused here, as the router refused them.
    if let Err(err) = crate::routes::dashboard_access::require_entitled(&state, &principal).await {
        return crate::error::ApiRejection(err).into_response();
    }
    // SEC-58: `system.columns` here names the columns of two `serving`
    // marts — exactly the names `GET /api/dashboard/fields` lists. Gate them
    // with the same SEC-20/SEC-50 check; an outsider gets the unknown-mart
    // 404 (no column name, no confirmation that the mart exists).
    match crate::routes::catalog::catalog_tenant_refusal(&state, &principal, &headers).await {
        Ok(Some(_)) => {
            let name = q.left.as_deref().unwrap_or("");
            return crate::error::ApiRejection(mart_not_found(name)).into_response();
        }
        Err(err) => return crate::error::ApiRejection(err).into_response(),
        Ok(None) => {}
    }
    let access = match crate::routes::catalog::table_access_for(&state, &principal).await {
        Ok(access) => access,
        Err(err) => return crate::error::ApiRejection(err).into_response(),
    };
    match join_suggestions_value(
        &state.clickhouse,
        &access,
        q.left.as_deref(),
        q.right.as_deref(),
    )
    .await
    {
        Ok(body) => (StatusCode::OK, ApiJson(body)).into_response(),
        Err(rejection) => crate::error::ApiRejection(rejection).into_response(),
    }
}

/// [`join_suggestions`]' body, shared with the assistant's `suggest_join`.
///
/// # Errors
///
/// 400 for a missing or malformed table name, 404 for an unknown table, and the
/// database's failure classified (never its text).
pub(crate) async fn join_suggestions_value(
    ch: &ChClient,
    access: &crate::table_access::TableAccess,
    left: Option<&str>,
    right: Option<&str>,
) -> Result<Value, ApiError> {
    use lakehouse_bi::joins::{ColumnMeta, suggest};
    use lakehouse_core::ident::{Ident, SqlLiteral};
    let table = |raw: Option<&str>| -> Result<String, ApiError> {
        let raw = raw
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| ApiError::BadRequest("left and right are required".to_owned()))?;
        let name = raw.strip_prefix("serving.").unwrap_or(raw);
        Ident::new(name)
            .map(|i| i.as_str().to_owned())
            .map_err(|_| ApiError::BadRequest("invalid table name".to_owned()))
    };
    let (left, right) = (table(left)?, table(right)?);
    // `GOV-7` D6: a caller's roles decide which tables it may see at all; a
    // hidden one answers the same 404 an unknown one answers.
    for name in [&left, &right] {
        if !access.allows_key(&serving_key(name)) {
            return Err(ApiError::NotFound(format!(
                "Gold mart '{name}' not found in serving."
            )));
        }
    }
    let sql = format!(
        "SELECT table, name, type, toString(is_in_sorting_key) AS key FROM system.columns \
         WHERE database='serving' AND table IN ({}, {}) ORDER BY position",
        SqlLiteral::from(left.as_str()),
        SqlLiteral::from(right.as_str())
    );
    let rows = ch
        .rows(&sql, None)
        .await
        .map_err(|failure| classify_dashboard_ch_error(&failure))?;
    let meta = |name: &str| -> Vec<ColumnMeta> {
        rows.iter()
            .filter(|r| r.get("table").and_then(Value::as_str) == Some(name))
            .filter_map(|r| {
                Some(ColumnMeta {
                    name: r.get("name").and_then(Value::as_str)?.to_owned(),
                    kind: ColumnKind::from_clickhouse_type(
                        r.get("type").and_then(Value::as_str).unwrap_or(""),
                    ),
                    in_sorting_key: r.get("key").and_then(Value::as_str) == Some("1"),
                })
            })
            .collect()
    };
    let (left_cols, right_cols) = (meta(&left), meta(&right));
    for (name, cols) in [(&left, &left_cols), (&right, &right_cols)] {
        if cols.is_empty() {
            return Err(ApiError::NotFound(format!(
                "Gold mart '{name}' not found in serving."
            )));
        }
    }
    let suggestions = suggest(&left_cols, &right_cols);
    Ok(json!({
        "left": left,
        "right": right,
        "pairs": suggestions.pairs,
        "rightKey": suggestions.right_key,
        "coversRightKey": suggestions.covers_right_key,
    }))
}

/// The canonical key a mart name names: `serving.<mart>`, accepting the
/// qualified spelling the console sometimes sends.
fn serving_key(mart: &str) -> String {
    if mart.contains('.') {
        crate::sql_rewrite::canonicalize(&[mart.to_owned()])
    } else {
        format!("serving.{mart}")
    }
}

/// `GOV-7` D6: the 404 sentence a hidden mart answers, the same one an
/// unknown mart answers.
fn mart_not_found(mart: &str) -> ApiError {
    let name = mart.strip_prefix("serving.").unwrap_or(mart);
    ApiError::NotFound(format!("Gold mart '{name}' not found in serving."))
}

/// `GOV-7` D6: drop every mart of the picker's `marts` list the caller's
/// roles hide. A mart whose name cannot be read as a table is kept only for
/// an unrestricted caller, like every other list here (fail closed).
fn retain_visible_marts(access: &crate::table_access::TableAccess, body: &mut Value) {
    if access.is_all() {
        return;
    }
    let Some(marts) = body.get_mut("marts").and_then(Value::as_array_mut) else {
        return;
    };
    marts.retain(|mart| {
        mart.get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| access.allows_key(&serving_key(name)))
    });
}

/// `GOV-29`: for each mart of the picker's `marts` list that the caller's
/// roles put a row filter on, replace its physical `rows` with `null` and
/// `countsWithheld: "row_filter"` — the `GOV-27` shape, so the console can
/// say the count is hidden instead of showing a number before the filter.
fn withhold_row_filtered_mart_rows(
    guard: &crate::routes::catalog::RowFilterGuard,
    body: &mut Value,
) {
    let Some(marts) = body.get_mut("marts").and_then(Value::as_array_mut) else {
        return;
    };
    for mart in marts {
        let key = mart
            .get("name")
            .and_then(Value::as_str)
            .map(|name| format!("serving.{name}"));
        if guard.withholds(key.as_deref()) {
            crate::routes::catalog::withhold_row_count(mart, "rows");
        }
    }
}

// ── /api/dashboard/records ──────────────────────────────────────────────

/// Query parameters for `GET /api/dashboard/records`.
#[derive(Debug, Default, Deserialize)]
pub struct RecordsQuery {
    #[serde(default)]
    mart: Option<String>,
    /// The id of the dashboard SQL source a tile is built on, read instead
    /// of `mart` (BI-18·B: records over a SQL source).
    #[serde(default, rename = "sqlSource", alias = "source")]
    sql_source: Option<String>,
    /// With `value`: the clicked column. Without both, the whole tile's rows.
    #[serde(default)]
    column: Option<String>,
    #[serde(default)]
    value: Option<String>,
    /// Rows per page, at most [`RECORDS_PAGE_MAX`].
    #[serde(default)]
    limit: Option<String>,
    /// Rows to skip, for the next page.
    #[serde(default)]
    offset: Option<String>,
    /// The dashboard's active filters (JSON list, as for `GET /api/dashboard`),
    /// so the list agrees with the number that was clicked.
    #[serde(default)]
    filters: Option<String>,
    /// BI-9: with `column` and `value`, `value` is a bucket of a chart
    /// grouped by this grain (a truncation), and the rows are those whose raw
    /// `column` falls in it, in the report time zone.
    #[serde(default)]
    grain: Option<String>,
    /// `BI-16` part A: the columns of a raw table (comma-separated, in
    /// order). With it the route lists those columns of the whole tile (no
    /// `column` or `value`), sorted by `sortColumn` and `sortDir`, through the
    /// same filters, role rewrite and page size as any records list.
    #[serde(default)]
    columns: Option<String>,
    /// With `columns`: the column to sort by.
    #[serde(default, rename = "sortColumn")]
    sort_column: Option<String>,
    /// With `sortColumn`: `asc` (default) or `desc`.
    #[serde(default, rename = "sortDir")]
    sort_dir: Option<String>,
    /// `BI-6`: the tile the list belongs to. The chart's own filters are part
    /// of what its numbers mean, so they narrow the list too, ahead of the
    /// dashboard's `filters`. The route reads a relation, not a tile, so
    /// without it the list is the relation's rows narrowed by `filters` only.
    #[serde(default)]
    chart: Option<String>,
    /// `BI-13`: with `chart`, the index (from 0) of one of the chart's other
    /// questions. The list is then that question's own source, filters and
    /// joins, not the chart's.
    #[serde(default)]
    layer: Option<String>,
    /// `BI-10`: with `column` and `value`, `value` is the lower edge of a bin
    /// of this width, and the rows are those whose raw number `column` falls in
    /// it (closed above when the bin is the last).
    #[serde(default, rename = "binWidth")]
    bin_width: Option<String>,
    /// `BI-11`: the parameter values the clicked tile was drawn with (JSON
    /// object), so a calculated column that names a parameter reads the same
    /// value as the number that was clicked. Absent: each default.
    #[serde(default)]
    params: Option<String>,
}

/// Rows per page: the default and the maximum (BI-18·B; the owner confirms 50
/// at QA).
const RECORDS_PAGE_MAX: u32 = 50;

/// `/^[a-zA-Z_][a-zA-Z0-9_]*$/` — the exact `IDENT` pattern used by
/// `records/route.ts` (distinct from the strip-only pattern in
/// `fields`/`values`).
fn is_strict_ident(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `s.replace(/\\/g, "\\\\").replace(/'/g, "''")`.
fn esc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\'', "''")
}

/// `GET /api/dashboard/records` — drill-down: raw Gold rows behind one
/// category value.
///
/// Same posture as [`get`]: `Policy::RequiresPermission("dashboard:read")`
/// guarantees a real `Extension<Principal>`, and the row query goes through
/// `policy_engine::rewrite_sql_for_roles` before it reaches `ClickHouse`.
/// Drill-down review fix: this route used to run
/// `SELECT * FROM serving.<mart>` with plain `ch.query`, so a column masked
/// (or rows filtered) on the tile came back unmasked one click later.
pub async fn records(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Query(q): Query<RecordsQuery>,
    headers: HeaderMap,
) -> ApiResult<ApiJson<Value>> {
    // BI-19 part B1 (plan D8): the entry check and the caller's rules first.
    let viewer = viewer_for(&state, &principal).await?;
    // BI-19 B1 review R4: somebody who holds only a rule must name a tile the
    // resolved viewer sees (`chart_own_filters` answers 404 for any other and
    // refuses a mart the tile does not read). Without `chart` the route reads
    // any mart or SQL source, which only `dashboard:read` may.
    if !principal.has("dashboard:read")
        && q.chart.as_deref().map(str::trim).is_none_or(str::is_empty)
    {
        return Err(ApiError::PermissionDenied("dashboard:read".to_owned()).into());
    }
    let placeholders = crate::sql_rewrite::PlaceholderValues {
        principal_id: Some(principal.id.uuid().to_string()),
        principal_tenant_ids: principal
            .tenant_ids
            .iter()
            .map(ToString::to_string)
            .collect(),
    };
    let obligations = PolicyEngineObligations::new(state.pg.as_deref(), &state.clickhouse);
    let time = crate::routes::settings::time_context(&state).await?;
    let loaded = crate::routes::params::load(
        &state.clickhouse,
        &[],
        q.params.as_deref(),
        crate::routes::params::OnRefusal::Fail,
    )
    .await?;
    let time = time.with_params(loaded.values);
    records_for_roles(
        &state.clickhouse,
        q,
        (&principal.role_names, &viewer),
        &placeholders,
        &obligations,
        &time,
        // `SEC-50` slice 2 M4: the rows are the caller's own read, so they
        // are gated as the caller — with the request's headers.
        &crate::routes::query::StatementGate::clickhouse(
            &state,
            crate::routes::query::GateActor::Caller {
                principal: &principal,
                headers: &headers,
            },
        ),
    )
    .await
    .map(ApiJson)
    .map_err(Into::into)
}

/// Fixed words for the dashboard's data routes (drill-down, filter values,
/// SQL-source fields).
const DASHBOARD_QUERY: upstream_error::Context = upstream_error::Context::new(
    "dashboard query",
    "The dashboard query failed.",
    "ClickHouse is unavailable.",
);

/// Classifies a `ClickHouse` failure on the dashboard's data routes
/// (drill-down, filter values, SQL-source fields) without forwarding its
/// text (AGENTS.md principle 4): a server-side error is a fixed 422,
/// anything else a fixed 503, both with a reference id; the real detail is
/// only logged.
pub(crate) fn classify_dashboard_ch_error(err: &lakehouse_clickhouse::ChError) -> ApiError {
    upstream_error::ch_error(&DASHBOARD_QUERY, err)
}

/// The relation a records list reads, with its columns.
struct RecordsRelation {
    from: lakehouse_bi::builder::Relation,
    cols: RelationColumns,
    /// What the response names it by: `("mart", name)` or `("sqlSource", id)`.
    label: (&'static str, String),
}

/// The relation named by `q`: a `serving` mart, or a SQL source passed
/// through the same `check_sql_source` gate it passed when saved.
async fn records_relation(
    ch: &ChClient,
    q: &RecordsQuery,
    joins: &[lakehouse_bi::joins::JoinSpec],
) -> Result<RecordsRelation, ApiError> {
    use lakehouse_bi::builder::Relation;
    if let Some(id) = q.sql_source.as_deref().filter(|s| !s.trim().is_empty()) {
        let source = lakehouse_bi::sources::get_source(ch, id)
            .await
            .map_err(|err| classify_dashboard_ch_error(&err))?
            .ok_or_else(|| {
                ApiError::NotFound("this chart's SQL source no longer exists".to_owned())
            })?;
        let sql = check_sql_source(&source.sql).map_err(|_| {
            ApiError::Unprocessable(
                "this chart's SQL source no longer passes the SQL check".to_owned(),
            )
        })?;
        return Ok(RecordsRelation {
            from: Relation::Sql(sql),
            cols: source.column_kinds(),
            label: ("sqlSource", source.id),
        });
    }
    let mart_raw = q.mart.clone().unwrap_or_default();
    let mart = mart_raw
        .strip_prefix("serving.")
        .unwrap_or(&mart_raw)
        .to_owned();
    if !is_strict_ident(&mart) {
        return Err(ApiError::BadRequest("invalid mart/column".to_owned()));
    }
    let cols_sql = format!(
        "SELECT name, type FROM system.columns WHERE database='serving' AND table='{}'",
        esc(&mart)
    );
    let rows = ch
        .rows(&cols_sql, None)
        .await
        .map_err(|err| classify_dashboard_ch_error(&err))?;
    if rows.is_empty() {
        return Err(ApiError::NotFound(format!("mart '{mart}' does not exist")));
    }
    let cols: RelationColumns = rows
        .iter()
        .filter_map(|r| {
            let name = r.get("name").and_then(Value::as_str)?;
            let ty = r.get("type").and_then(Value::as_str).unwrap_or("");
            Some((name.to_owned(), ColumnKind::from_clickhouse_type(ty)))
        })
        .collect();
    let ident = lakehouse_core::ident::Ident::new(mart.clone())
        .map_err(|_| ApiError::BadRequest("invalid mart/column".to_owned()))?;
    if !joins.is_empty() {
        // BI-7: the tile joins other tables; the list reads the same flat
        // relation, so the joined columns are there and every table is read
        // through the caller's role rewrite.
        let all = mart_columns(ch)
            .await
            .map_err(|err| classify_dashboard_ch_error(&err))?;
        let joined = lakehouse_bi::joins::chart_relation(&ident, joins, &all).map_err(|_| {
            ApiError::Unprocessable("this tile's joins no longer apply to its data".to_owned())
        })?;
        return Ok(RecordsRelation {
            from: joined.from,
            cols: joined.cols,
            label: ("mart", mart),
        });
    }
    Ok(RecordsRelation {
        from: Relation::Mart(ident),
        cols,
        label: ("mart", mart),
    })
}

/// BI-8: a records list can name a calculated field of the tile's source as
/// the clicked column, a listed column or the sort column. Only the fields it
/// names are applied (each as a column of the relation), so a plain "view
/// records" shows the source's own columns and nothing is computed that was
/// not asked for. An aggregate field is refused, and a formula that no longer
/// checks out is a 422 with our sentence, never other rows.
async fn with_calculated_columns(
    ch: &ChClient,
    relation: RecordsRelation,
    (q, own): (&RecordsQuery, &[FilterDef]),
    time: &TimeContext,
) -> Result<RecordsRelation, ApiError> {
    use lakehouse_bi::fields::{self, SourceKind};
    let mut names: Vec<&str> = q
        .columns
        .as_deref()
        .unwrap_or_default()
        .split(',')
        .collect();
    names.extend(q.column.as_deref());
    names.extend(q.sort_column.as_deref());
    // BI-6: a per-row field the chart filters on is a column of the list too.
    names.extend(own.iter().map(|f| f.column.as_str()));
    names.retain(|n| !n.is_empty() && !relation.cols.contains_key(*n));
    if names.is_empty() {
        return Ok(relation);
    }
    let kind = if relation.label.0 == "mart" {
        SourceKind::Mart
    } else {
        SourceKind::SqlSource
    };
    let found = fields::list_fields_for(ch, kind, &relation.label.1)
        .await
        .map_err(|err| classify_dashboard_ch_error(&err))?;
    let prepared =
        fields::prepare_named(&found, &names, relation.from.clone(), &relation.cols, time)
            .map_err(ApiError::Unprocessable)?;
    Ok(match prepared {
        Some(p) => RecordsRelation {
            from: p.from,
            cols: p.cols,
            label: relation.label,
        },
        None => relation,
    })
}

/// `filters` narrowed to the ones the tile of `chart` is given (`BI-18` part
/// C): a records list, an export or a drill of a tile on one tab must not take
/// a filter tied to another, as the tile itself does not.
///
/// Nothing is read when no filter is tied to a tab. A board that cannot be
/// read leaves every filter on: the result can only be narrower than the tile,
/// never wider, and the failure is logged under a reference.
pub(crate) async fn filters_for_chart_tab(
    ch: &ChClient,
    chart: &StoredChartSpec,
    filters: Vec<FilterDef>,
) -> Vec<FilterDef> {
    if !filters
        .iter()
        .any(|f| f.tabs.as_ref().is_some_and(|t| !t.is_empty()))
    {
        return filters;
    }
    // `chart` was found through a viewer-scoped read by the caller, so its board
    // is one that viewer may see; the board is read here only for its tabs.
    let board = match store::get_board(ch, &chart.board, &Viewer::system()).await {
        Ok(Some(board)) => board,
        Ok(None) => return filters,
        Err(err) => {
            let _ = upstream_error::report_ch(&upstream_error::DATABASE, &err);
            return filters;
        }
    };
    lakehouse_bi::layout::filters_for_chart(
        &filters,
        board.tabs.as_deref().unwrap_or_default(),
        &board.layout.unwrap_or_default(),
        &chart.spec.id,
    )
    .into_owned()
}

/// The own filters of the tile `q.chart` names (`BI-6`), or none when it names
/// no tile. The tile must read the relation the query names: its filters mean
/// nothing over another one.
async fn chart_own_filters(
    ch: &ChClient,
    q: &RecordsQuery,
    dashboard_filters: Vec<FilterDef>,
    viewer: &Viewer,
) -> Result<TileFilters, ApiError> {
    let Some(id) = q.chart.as_deref().map(str::trim).filter(|c| !c.is_empty()) else {
        return Ok(TileFilters {
            own: Vec::new(),
            joins: Vec::new(),
            dashboard: dashboard_filters,
        });
    };
    // A tile in the trash, or on another user's personal board, is "this tile
    // does not exist" (BI-18 part C, part 2).
    let stored = store::list_stored_charts(ch, viewer)
        .await
        .map_err(|err| classify_dashboard_ch_error(&err))?;
    let chart = stored
        .iter()
        .find(|c| c.spec.id == id)
        .ok_or_else(|| ApiError::NotFound("this tile does not exist".to_owned()))?;
    // BI-13: a click on one of the chart's other questions lists that
    // question's rows; its source, filters and joins are the ones to check and
    // apply, never the chart's.
    let layer = layer_of(chart, q.layer.as_deref())?;
    let (sql_source, mart, own, joins) = match layer {
        Some(l) => (
            l.sql_source
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            l.mart.as_str(),
            l.filters.clone().unwrap_or_default(),
            l.joins.clone().unwrap_or_default(),
        ),
        None => (
            chart.def.sql_source.as_deref(),
            chart.def.mart.as_str(),
            chart.def.shape.own_filters().to_vec(),
            chart.def.shape.joins_list().to_vec(),
        ),
    };
    let reads_same = if let Some(source) = q.sql_source.as_deref().filter(|s| !s.trim().is_empty())
    {
        sql_source == Some(source)
    } else {
        sql_source.is_none()
            && q.mart
                .as_deref()
                .is_some_and(|m| m.strip_prefix("serving.").unwrap_or(m) == mart)
    };
    if !reads_same {
        return Err(ApiError::BadRequest(
            "this tile does not read this data".to_owned(),
        ));
    }
    // BI-2: a segment in the tile's filters is its filters here too, so the
    // records behind a mark are the rows the mark was drawn from.
    let own = expand_tile_segments(ch, own, sql_source, mart).await?;
    // BI-18 part C: only the dashboard filters the tile itself is given.
    let dashboard = filters_for_chart_tab(ch, chart, dashboard_filters).await;
    Ok(TileFilters {
        own,
        joins,
        dashboard,
    })
}

/// What [`chart_own_filters`] found for a tile: its own filters and joins, and
/// the dashboard filters it is given.
struct TileFilters {
    own: Vec<FilterDef>,
    joins: Vec<lakehouse_bi::joins::JoinSpec>,
    dashboard: Vec<FilterDef>,
}

/// `filters` with each `{ "segment": … }` replaced by the segment's filters,
/// read for the tile's source (`BI-2`). A segment that is gone is a 422 with
/// our sentence, never a records list that ignores the condition.
async fn expand_tile_segments(
    ch: &ChClient,
    filters: Vec<FilterDef>,
    sql_source: Option<&str>,
    mart: &str,
) -> Result<Vec<FilterDef>, ApiError> {
    if filters.iter().all(|f| f.segment.is_none()) {
        return Ok(filters);
    }
    let (kind, id) = match sql_source {
        Some(s) => (lakehouse_bi::fields::SourceKind::SqlSource, s),
        None => (lakehouse_bi::fields::SourceKind::Mart, mart),
    };
    let segments = lakehouse_bi::metrics::list_segments(ch)
        .await
        .map_err(|err| classify_dashboard_ch_error(&err))?;
    lakehouse_bi::metrics::expand_segments(&filters, &|name| {
        segments
            .iter()
            .find(|s| s.name == name && s.source_kind == kind && s.source_id == id)
            .map(|s| s.filters.clone())
    })
    .map_err(ApiError::Unprocessable)
}

/// The question `layer` names on `chart` (`BI-13`), or `None` when it names
/// none: the chart itself.
fn layer_of<'a>(
    chart: &'a StoredChartSpec,
    layer: Option<&str>,
) -> Result<Option<&'a lakehouse_bi::layers::LayerDef>, ApiError> {
    let Some(raw) = layer.map(str::trim).filter(|l| !l.is_empty()) else {
        return Ok(None);
    };
    let index: usize = raw
        .parse()
        .map_err(|_| ApiError::BadRequest("layer must be a whole number".to_owned()))?;
    chart
        .def
        .shape
        .layers_list()
        .get(index)
        .map(Some)
        .ok_or_else(|| ApiError::NotFound("this tile has no such question".to_owned()))
}

/// `own` (the chart's filters) ahead of `dashboard`'s, after checking that
/// each of the chart's filters still applies to the relation's columns. A
/// filter that does not is a 422 with our sentence, never the same list
/// without it: the list would show rows the tile does not count.
fn with_chart_filters(
    own: &[FilterDef],
    dashboard: Vec<FilterDef>,
    cols: &RelationColumns,
    time: &TimeContext,
) -> Result<Vec<FilterDef>, ApiError> {
    if own.is_empty() {
        return Ok(dashboard);
    }
    let outcome = lakehouse_bi::builder::filter_predicates(cols, &[], own, time);
    if !outcome.skipped.is_empty() {
        return Err(ApiError::Unprocessable(
            "this tile's own filters no longer apply to its data".to_owned(),
        ));
    }
    Ok(own.iter().cloned().chain(dashboard).collect())
}

/// A page size or offset: absent means `default`; text that is not a
/// non-negative whole number is a 400 of ours.
fn records_number(raw: Option<&str>, name: &str, default: u64) -> Result<u64, ApiError> {
    match raw.map(str::trim).filter(|t| !t.is_empty()) {
        None => Ok(default),
        Some(t) => t.parse::<u64>().map_err(|_| {
            ApiError::BadRequest(format!("{name} must be a non-negative whole number"))
        }),
    }
}

/// What the records list is narrowed to (BI-9). With a `grain` the value is a
/// bucket the tile printed, and the rows are those whose raw column falls in
/// it, computed here in the report zone. A grain on a column it does not fit
/// (a plain date has no hour, a text column no date), or one that is a part
/// of the date, is refused, never read as "everything".
fn records_value<'a>(
    drill: Option<&'a (lakehouse_core::ident::Ident, &'a str)>,
    cols: &RelationColumns,
    (grain, bin_width): (Option<&str>, Option<&str>),
) -> Result<Option<lakehouse_bi::builder::RecordsValue<'a>>, ApiError> {
    use lakehouse_bi::builder::RecordsValue;
    // BI-10: a bin is a number column, an edge and a width, all checked here;
    // it is not a grain.
    if let Some(width) = bin_width.map(str::trim).filter(|w| !w.is_empty()) {
        let (Some((ident, text)), None) = (drill, grain) else {
            return Err(ApiError::BadRequest(
                "binWidth needs a column and a value, and no grain".to_owned(),
            ));
        };
        let number = |raw: &str| raw.trim().parse::<f64>().ok().filter(|v| v.is_finite());
        let (Some(lower), Some(width)) = (number(text), number(width)) else {
            return Err(ApiError::BadRequest(
                "a bin is a number and a width".to_owned(),
            ));
        };
        if !(lakehouse_bi::bin::MIN_WIDTH..=lakehouse_bi::bin::MAX_WIDTH).contains(&width)
            || cols.get(ident.as_str()) != Some(&ColumnKind::Number)
        {
            return Err(ApiError::BadRequest(
                "bins are for number columns of a sensible width".to_owned(),
            ));
        }
        return Ok(Some(RecordsValue::Bin {
            column: ident,
            lower,
            width,
        }));
    }
    let bucket_grain = parse_grain_param(grain)?;
    match (drill, bucket_grain) {
        (Some((ident, text)), Some(grain)) => {
            let kind = cols
                .get(ident.as_str())
                .copied()
                .unwrap_or(ColumnKind::Text);
            if !grain.supports(ChartKind::Line, Some(kind)) {
                return Err(ApiError::BadRequest(
                    "grain does not fit this column".to_owned(),
                ));
            }
            Ok(Some(RecordsValue::Bucket {
                column: ident,
                kind,
                grain,
                text,
            }))
        }
        (None, Some(_)) => Err(ApiError::BadRequest(
            "grain needs a column and a value".to_owned(),
        )),
        (Some((ident, text)), None) => Ok(Some(RecordsValue::Equals(ident, text))),
        (None, None) => Ok(None),
    }
}

/// [`records`]' body, taking the principal's roles and placeholders
/// explicitly so the enforcement path can be tested against a mock
/// `ClickHouse` and a real policy row.
///
/// BI-18·B: the statements come from [`lakehouse_bi::builder::records_sql`],
/// the builder's own relation and filter machinery, so a mart and a SQL
/// source share one path; both the page and the total go through the role
/// rewrite.
async fn records_for_roles(
    ch: &ChClient,
    q: RecordsQuery,
    (roles, viewer): (&[String], &Viewer),
    placeholders: &crate::sql_rewrite::PlaceholderValues,
    obligations: &PolicyEngineObligations<'_>,
    time: &TimeContext,
    gate: &crate::routes::query::StatementGate<'_>,
) -> Result<Value, ApiError> {
    let limit = u32::try_from(records_number(
        q.limit.as_deref(),
        "limit",
        u64::from(RECORDS_PAGE_MAX),
    )?)
    .unwrap_or(RECORDS_PAGE_MAX)
    .clamp(1, RECORDS_PAGE_MAX);
    let offset = records_number(q.offset.as_deref(), "offset", 0)?;
    let dashboard_filters = parse_filters_param(q.filters.as_deref())?.unwrap_or_default();
    let TileFilters {
        own,
        joins,
        dashboard: dashboard_filters,
    } = chart_own_filters(ch, &q, dashboard_filters, viewer).await?;

    // A drill is a column and a value together; neither is the whole tile.
    let drill = match (
        q.column.as_deref().filter(|c| !c.is_empty()),
        q.value.as_deref(),
    ) {
        (Some(column), Some(value)) => Some((column, value)),
        (None, None) => None,
        _ => {
            return Err(ApiError::BadRequest(
                "column and value go together".to_owned(),
            ));
        }
    };
    // BI-19 B2 re-review S4-b: a bare `sqlSource=` resolves a source by id, so
    // it is the same 404 as an unknown source when the source sits in a folder
    // the caller cannot see. With a chart the dashboard governs (the chart was
    // found through the viewer above), so a tile on a visible dashboard keeps
    // reading its source.
    if q.chart.as_deref().is_none_or(|c| c.trim().is_empty())
        && let Some(id) = q
            .sql_source
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        crate::routes::dashboard_sources::visible_source(ch, viewer, id).await?;
    }
    let relation = records_relation(ch, &q, &joins).await?;
    let relation = with_calculated_columns(ch, relation, (&q, &own), time).await?;
    let filters = with_chart_filters(&own, dashboard_filters, &relation.cols, time)?;
    if q.columns.is_some() {
        if drill.is_some() {
            return Err(ApiError::BadRequest(
                "columns cannot be combined with column and value".to_owned(),
            ));
        }
        let sql = rows_statements(&q, &relation, &filters, (limit, offset), time)?;
        return run_records(
            ch,
            &relation,
            sql,
            (limit, offset),
            None,
            (roles, placeholders, obligations),
            gate,
        )
        .await;
    }
    let drill = match drill {
        Some((column, value)) => {
            let ident = lakehouse_core::ident::Ident::new(column.to_owned())
                .map_err(|_| ApiError::BadRequest("invalid mart/column".to_owned()))?;
            if !relation.cols.contains_key(column) {
                return Err(ApiError::BadRequest(format!(
                    "column '{column}' does not exist"
                )));
            }
            Some((ident, value))
        }
        None => None,
    };
    let value = records_value(
        drill.as_ref(),
        &relation.cols,
        (q.grain.as_deref(), q.bin_width.as_deref()),
    )?;
    let sql = lakehouse_bi::builder::records_sql(
        &relation.from,
        &relation.cols,
        &filters,
        value,
        limit,
        offset,
        time,
    );

    run_records(
        ch,
        &relation,
        sql,
        (limit, offset),
        drill.as_ref().map(|(c, v)| (c.as_str(), *v)),
        (roles, placeholders, obligations),
        gate,
    )
    .await
}

/// Run a records list's two statements through the caller's role rewrite and
/// shape the response: one page of rows, the total, and the filters the
/// relation could not honour.
async fn run_records(
    ch: &ChClient,
    relation: &RecordsRelation,
    sql: lakehouse_bi::builder::RecordsSql,
    (limit, offset): (u32, u64),
    drill: Option<(&str, &str)>,
    (roles, placeholders, obligations): (
        &[String],
        &crate::sql_rewrite::PlaceholderValues,
        &PolicyEngineObligations<'_>,
    ),
    gate: &crate::routes::query::StatementGate<'_>,
) -> Result<Value, ApiError> {
    let rewrite = |statement: String| async move {
        crate::policy_engine::rewrite_sql_for_roles(
            &statement,
            &sqlparser::dialect::ClickHouseDialect {},
            crate::sql_rewrite::Engine::ClickHouse,
            roles,
            placeholders,
            obligations,
        )
        .await
        // BI-16 C3 review S6: the English `RegionOf` sentence, not the fixed
        // one, when the refused statement does a region lookup; GOV-7 D5:
        // one mapping for every refusal, so a hidden table answers 404.
        .map_err(|err| crate::routes::support::enforcement_refusal(&statement, &err))
    };
    // `SEC-50` slice 2 M1/M4: the tenant gate runs BEFORE the rewrite, so a
    // drill-down that may not read its table is refused before the engine is
    // asked about it at all.
    gate.check(&sql.rows).await?;
    gate.check(&sql.count).await?;
    let rows_sql = rewrite(sql.rows).await?;
    let count_sql = rewrite(sql.count).await?;
    let result = ch
        .query(&rows_sql, None)
        .await
        .map_err(|err| classify_dashboard_ch_error(&err))?;
    let counted = ch
        .rows(&count_sql, None)
        .await
        .map_err(|err| classify_dashboard_ch_error(&err))?;
    // `count()` is a UInt64, which ClickHouse quotes in JSON; a count that is
    // neither text nor number is not invented as 0.
    let total = counted
        .first()
        .and_then(|r| r.get("n"))
        .and_then(|n| {
            n.as_u64()
                .or_else(|| n.as_str().and_then(|t| t.parse().ok()))
        })
        .ok_or_else(|| ApiError::Internal("database error".to_owned()))?;
    let columns: Vec<String> = result.meta.iter().map(|m| m.name.clone()).collect();
    let mut body = json!({
        "columns": columns,
        "rows": result.data,
        "total": total,
        "limit": limit,
        "offset": offset,
        "column": drill.map(|(c, _)| c),
        "value": drill.map(|(_, v)| v),
        "filtersSkipped": sql.skipped,
    });
    body[relation.label.0] = json!(relation.label.1);
    Ok(body)
}

/// The statements of a raw table's page (`BI-16` part A): its columns and sort
/// from the query, checked against the relation like a saved definition is.
fn rows_statements(
    q: &RecordsQuery,
    relation: &RecordsRelation,
    filters: &[FilterDef],
    page: (u32, u64),
    time: &TimeContext,
) -> Result<lakehouse_bi::builder::RecordsSql, ApiError> {
    let fields = lakehouse_bi::tables::TableFields {
        columns: Some(
            q.columns
                .as_deref()
                .unwrap_or_default()
                .split(',')
                .map(str::to_owned)
                .collect(),
        ),
        sort_column: q.sort_column.clone().filter(|c| !c.is_empty()),
        sort_dir: q.sort_dir.clone().filter(|d| !d.is_empty()),
        ..lakehouse_bi::tables::TableFields::default()
    };
    let known: std::collections::HashSet<String> = relation.cols.keys().cloned().collect();
    let plan = lakehouse_bi::tables::plan_rows(&fields, &known).map_err(ApiError::BadRequest)?;
    Ok(lakehouse_bi::builder::rows_page_sql(
        &relation.from,
        &relation.cols,
        filters,
        &plan,
        page,
        time,
    ))
}

// ── /api/dashboard/chart-export and /table-export (BI-16 part A, T8; BI-1 T2) ──

/// Query parameters for `GET /api/dashboard/table-export`, the older route
/// (CSV, raw values, a raw table only). It runs the same code as
/// `chart-export` with those three things fixed.
#[derive(Debug, Default, Deserialize)]
pub struct TableExportQuery {
    /// The raw-table tile to export (its stored definition decides the
    /// columns, labels and relation; the caller names nothing but the tile).
    #[serde(default)]
    chart: Option<String>,
    /// The dashboard's active filters (JSON list), as for the records route.
    #[serde(default)]
    filters: Option<String>,
    /// The sort the viewer chose on the tile, in place of the saved one.
    #[serde(default, rename = "sortColumn")]
    sort_column: Option<String>,
    #[serde(default, rename = "sortDir")]
    sort_dir: Option<String>,
    /// `BI-11`: the parameter values the tile was drawn with (JSON object), so
    /// a calculated column that names a parameter exports the value the viewer
    /// saw. Absent: each default.
    #[serde(default)]
    params: Option<String>,
}

/// Query parameters for `GET /api/dashboard/chart-export` (`BI-1`, D6): the
/// tile, the file kind, and everything the dashboard page itself sends to read
/// the tile, so the file holds the rows the viewer saw (no second encoding).
#[derive(Debug, Default, Deserialize)]
pub struct ChartExportQuery {
    /// The tile to download.
    #[serde(default)]
    pub(crate) chart: Option<String>,
    /// `xlsx` or `csv` (default `csv`), or `png` (`BI-19` part D: the chart as an image).
    #[serde(default)]
    pub(crate) format: Option<String>,
    /// `formatted` (default) or `raw`.
    #[serde(default)]
    pub(crate) values: Option<String>,
    /// The dashboard's active filters (JSON list), as `GET /api/dashboard`.
    #[serde(default)]
    pub(crate) filters: Option<String>,
    /// The sort the viewer chose on a raw table, in place of the saved one.
    #[serde(default, rename = "sortColumn")]
    pub(crate) sort_column: Option<String>,
    #[serde(default, rename = "sortDir")]
    pub(crate) sort_dir: Option<String>,
    /// The parameter values the tile was drawn with (JSON object).
    #[serde(default)]
    pub(crate) params: Option<String>,
    /// The year list a built-in dashboard filters by (`1,2`), as `GET /api/dashboard`.
    #[serde(default)]
    pub(crate) year: Option<String>,
    /// The grain switch, as `GET /api/dashboard`.
    #[serde(default)]
    pub(crate) grain: Option<String>,
}

impl ChartExportQuery {
    /// The query a scheduled report reads one chart's file with (`RPT-1`, plan
    /// D4): the same fields the console's menu sends, with the subscription's
    /// own filter, parameter and grain text, so the file holds the rows the
    /// subscription's dashboard shows.
    pub(crate) fn for_report(
        chart: &str,
        (format, values): (&str, &str),
        dashboard: &crate::routes::pdf_export::DashboardValues<'_>,
    ) -> Self {
        Self {
            chart: Some(chart.to_owned()),
            format: Some(format.to_owned()),
            values: Some(values.to_owned()),
            filters: dashboard.filters.map(str::to_owned),
            sort_column: None,
            sort_dir: None,
            params: dashboard.params.map(str::to_owned),
            year: None,
            grain: dashboard.grain.map(str::to_owned),
        }
    }
}

impl From<TableExportQuery> for ChartExportQuery {
    fn from(q: TableExportQuery) -> Self {
        Self {
            chart: q.chart,
            format: Some("csv".to_owned()),
            values: Some("raw".to_owned()),
            filters: q.filters,
            sort_column: q.sort_column,
            sort_dir: q.sort_dir,
            params: q.params,
            year: None,
            grain: None,
        }
    }
}

/// A name safe in a file name from a title: letters, digits, `-` and `_` only,
/// so it can sit in a `Content-Disposition` header unquoted-safe. `fallback`
/// when nothing is left.
pub(crate) fn file_slug(title: &str, fallback: &str) -> String {
    let slug: String = title
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let slug = slug
        .split('-')
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if slug.is_empty() {
        fallback.to_owned()
    } else {
        slug
    }
}

/// A file name from a tile's title (see [`file_slug`]). A file that was cut at
/// the row cap says so in its name (feature decision 8).
///
/// `BI-28`: a file made while an active filter did not apply to the tile ends
/// its name with `-filters-not-applied`, so the reader sees it outside the
/// file; the body of a CSV or TSV is not changed.
pub(crate) fn export_file_name(
    title: &str,
    extension: &str,
    (cut_at, filters_skipped): (Option<u32>, bool),
) -> String {
    let slug = file_slug(title, "table");
    let cut = cut_at.map_or_else(String::new, |rows| format!("-first-{rows}-rows"));
    let note = if filters_skipped {
        "-filters-not-applied"
    } else {
        ""
    };
    format!("{slug}{cut}{note}.{extension}")
}

/// What one download did, for the audit record.
struct ExportOutcome {
    action: &'static str,
    rows: usize,
    cut: bool,
    /// Which limit cut the file (`rows` or `bytes`), `None` when it was whole.
    cut_by: Option<&'static str>,
    cap: u32,
    format: crate::export::FileFormat,
    values: crate::export::Values,
    /// `BI-28`: a dashboard filter was left out of the file.
    filters_skipped: bool,
}

/// The audit entry of one download (a chart's file or a dashboard's PDF),
/// written before the file is returned: a download that cannot be recorded is
/// not handed over (`BI-1` D8). One writer for every kind of download.
pub(crate) async fn record_download_audit(
    state: &AppState,
    principal: &Principal,
    (action, resource_kind, resource_id): (&str, &str, &str),
    args: Value,
) -> Result<(), ApiError> {
    let pool = state
        .pg
        .as_deref()
        .ok_or_else(|| ApiError::Unavailable("the audit store is unavailable".to_owned()))?;
    let event = lakehouse_store::audit::NewAuditEvent {
        principal_id: Some(principal.id.uuid().to_string()),
        principal_kind: Some(principal.kind_for_audit().to_owned()),
        actor_label: Some(principal.display_name.clone()),
        action: action.to_owned(),
        resource_kind: Some(resource_kind.to_owned()),
        resource_id: Some(resource_id.to_owned()),
        args: Some(args),
        outcome: "executed".to_owned(),
        ..lakehouse_store::audit::NewAuditEvent::default()
    };
    lakehouse_store::audit::insert(pool, event)
        .await
        .map(|_| ())
        .map_err(|err| {
            tracing::warn!(%err, "failed to record a download; the download is refused");
            ApiError::Unavailable("the audit store is unavailable".to_owned())
        })
}

/// The audit entry of one chart download.
async fn record_export_audit(
    state: &AppState,
    principal: &Principal,
    chart: &StoredChartSpec,
    outcome: &ExportOutcome,
) -> Result<(), ApiError> {
    record_download_audit(
        state,
        principal,
        (outcome.action, "dashboard_tile", &chart.spec.id),
        json!({
            "board": chart.board,
            "tile": chart.spec.id,
            "rows": outcome.rows,
            "cut": outcome.cut,
            // BI-27: a file the byte cap cut says so in the audit row, with
            // the cap it met, as the row cap does.
            "cutBy": outcome.cut_by,
            "cap": outcome.cap,
            "byteCap": crate::export::EXPORT_BYTE_CAP,
            "format": outcome.format.extension(),
            "values": if outcome.values == crate::export::Values::Raw { "raw" } else { "formatted" },
            // BI-28: the same sentence the file carries, so the record says
            // what the file did not apply.
            "note": outcome.filters_skipped.then_some(crate::export::FILTERS_NOT_APPLIED),
        }),
    )
    .await
}

/// The tile's visible columns in order (a hidden one is left out) and the
/// label each carries in the file's header.
fn export_columns(chart: &StoredChartSpec) -> (Vec<String>, Vec<String>) {
    let settings = chart.def.tables.column_settings.clone().unwrap_or_default();
    let shown: Vec<String> = chart
        .def
        .tables
        .columns
        .clone()
        .unwrap_or_default()
        .into_iter()
        .filter(|c| settings.get(c).is_none_or(|s| s.hidden != Some(true)))
        .collect();
    // QA LH-BI-7-04 (BI-55, D10): on a chart with a join a column with no
    // label of its own reads `table.column` in the file's header, as the
    // record list does; a typed label still wins. A chart with no join keeps
    // the column's own name, so nothing changes there.
    let joined = !chart.def.shape.joins_list().is_empty();
    let labels = shown
        .iter()
        .map(|c| {
            if let Some(label) = settings.get(c).and_then(|s| s.label.clone()) {
                return label;
            }
            if joined {
                lakehouse_bi::joins::display_name(c)
            } else {
                c.clone()
            }
        })
        .collect();
    (shown, labels)
}

/// The statement of a raw-table export: the tile's visible columns, its saved
/// sort or the viewer's, the dashboard's filters, and one row more than the
/// cap so a cut is seen.
fn export_statement(
    chart: &StoredChartSpec,
    relation: &RecordsRelation,
    q: &ChartExportQuery,
    (shown, filters): (&[String], &[FilterDef]),
    time: &TimeContext,
) -> Result<(String, bool), ApiError> {
    let chosen_sort = q.sort_column.clone().filter(|c| !c.is_empty());
    let fields = lakehouse_bi::tables::TableFields {
        columns: Some(shown.to_vec()),
        sort_column: chosen_sort
            .clone()
            .or_else(|| chart.def.tables.sort_column.clone()),
        sort_dir: if chosen_sort.is_some() {
            q.sort_dir.clone().filter(|d| !d.is_empty())
        } else {
            chart.def.tables.sort_dir.clone()
        },
        ..lakehouse_bi::tables::TableFields::default()
    };
    let known: HashSet<String> = relation.cols.keys().cloned().collect();
    let plan = lakehouse_bi::tables::plan_rows(&fields, &known).map_err(ApiError::BadRequest)?;
    let page = lakehouse_bi::builder::rows_page_sql(
        &relation.from,
        &relation.cols,
        filters,
        &plan,
        (crate::export::EXPORT_ROW_CAP + 1, 0),
        time,
    );
    Ok((page.rows, !page.skipped.is_empty()))
}

/// The statement of a raw table's rows, with the labels of its columns.
async fn rows_export_statement(
    ch: &ChClient,
    chart: &StoredChartSpec,
    q: &ChartExportQuery,
    dashboard_filters: Vec<FilterDef>,
    time: &TimeContext,
) -> Result<(String, HashMap<String, String>, bool), ApiError> {
    let (shown, labels) = export_columns(chart);
    // BI-28: the columns the file shows and the one it sorts by go into the
    // relation's query, so a calculated field among them is added to the
    // relation as it is for the records list (it is not a column of the mart).
    let sort_column = q
        .sort_column
        .clone()
        .filter(|c| !c.is_empty())
        .or_else(|| chart.def.tables.sort_column.clone());
    let relation_query = RecordsQuery {
        mart: Some(chart.def.mart.clone()),
        sql_source: chart.def.sql_source.clone(),
        columns: Some(shown.join(",")),
        sort_column,
        ..RecordsQuery::default()
    };
    let relation = records_relation(ch, &relation_query, chart.def.shape.joins_list()).await?;
    // BI-6: the chart's own filters narrow the file as they narrow the tile.
    // BI-2: a segment is its filters in the file too.
    let own = expand_tile_segments(
        ch,
        chart.def.shape.own_filters().to_vec(),
        chart.def.sql_source.as_deref(),
        &chart.def.mart,
    )
    .await?;
    let own = own.as_slice();
    let relation = with_calculated_columns(ch, relation, (&relation_query, own), time).await?;
    let filters = with_chart_filters(own, dashboard_filters, &relation.cols, time)?;
    let (statement, skipped) = export_statement(chart, &relation, q, (&shown, &filters), time)?;
    Ok((statement, shown.into_iter().zip(labels).collect(), skipped))
}

/// The statement a grouped tile (a chart, a pivot, a summary table, a KPI)
/// reads, built the way `GET /api/dashboard` builds it for that tile, so the
/// file holds what the tile shows. The tile's own row limit stays: a grouped
/// chart exports its own result (feature decision 8).
async fn grouped_export_statement(
    ch: &ChClient,
    (viewer, chart): (&Viewer, &StoredChartSpec),
    q: &ChartExportQuery,
    filters: &[FilterDef],
    time: &TimeContext,
) -> Result<(String, bool), ApiError> {
    let years: Vec<i64> = q
        .year
        .as_deref()
        .unwrap_or("")
        .split(',')
        .filter_map(|s| s.trim().parse::<i64>().ok())
        .collect();
    let board_id = if chart.board.is_empty() {
        store::DEFAULT_BOARD_ID
    } else {
        chart.board.as_str()
    };
    let board = store::get_board(ch, board_id, viewer)
        .await
        .map_err(|err| classify_dashboard_ch_error(&err))?;
    let saved_grain = board
        .as_ref()
        .and_then(|b| b.grain.as_deref())
        .and_then(Grain::parse)
        .filter(|g| g.is_truncation());
    let grain = match parse_grain_request(q.grain.as_deref())? {
        GrainRequest::Switch(g) => Some(g),
        GrainRequest::Own => None,
        GrainRequest::Saved => saved_grain,
    };
    let fields = lakehouse_bi::fields::list_catalog_fields(ch)
        .await
        .map_err(|err| classify_dashboard_ch_error(&err))?;
    let fields = lakehouse_bi::fields::FieldCatalog::from_fields(fields);
    let cols = mart_columns(ch)
        .await
        .map_err(|err| classify_dashboard_ch_error(&err))?;
    let sources = sources_for(ch, std::iter::once(chart))
        .await
        .map_err(|err| classify_dashboard_ch_error(&err))?;
    let read = ReadContext {
        time,
        grain,
        fields: &fields,
    };
    let effective = effective_chart(chart, &cols, &sources, &read).map_err(ApiError::BadRequest)?;
    stored_chart_sql(&effective, &years, filters, &cols, &sources, &read)
        .map(|filtered| (filtered.sql, !filtered.skipped.is_empty()))
        .map_err(|message| ApiError::Unprocessable(message.to_owned()))
}

/// The header of each column and the value format of each, by column name.
///
/// A column's format is the chart's per-value one; a numeric column without
/// one takes the chart's default format unless it is the tile's dimension or
/// breakdown (a year or an id is not an amount). A metric's saved hint is not
/// read here: the file has the chart's formats only.
fn export_labels_and_formats(
    chart: &StoredChartSpec,
    labels: HashMap<String, String>,
    names: &[String],
    types: &[String],
) -> (
    HashMap<String, String>,
    HashMap<String, lakehouse_bi::style::ValueFormat>,
) {
    let style = &chart.def.style;
    let mut formats = HashMap::new();
    for (i, name) in names.iter().enumerate() {
        if let Some(f) = style.value_formats.get(name) {
            formats.insert(name.clone(), f.clone());
            continue;
        }
        let numeric = types.get(i).is_some_and(|t| is_numeric_type(t));
        let is_axis = *name == chart.def.dimension || chart.def.breakdown.as_deref() == Some(name);
        if let (true, false, Some(f)) = (numeric, is_axis, &style.format) {
            formats.insert(name.clone(), f.clone());
        }
    }
    (labels, formats)
}

/// The download response: the file streamed from disk, with the counts the
/// console tells the person (`X-Export-Rows`, `X-Export-Cut`, `X-Export-Cap`).
/// The body is a file, not a JSON value, so it bypasses `ApiJson`.
fn export_response(
    written: crate::export::Written,
    file_name: &str,
    format: crate::export::FileFormat,
    (cap, cut_by): (u32, Option<&'static str>),
) -> Response {
    let body = axum::body::Body::from_stream(tokio_util::io::ReaderStream::new(written.file));
    (
        [
            (header::CONTENT_TYPE, format.content_type().to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{file_name}\""),
            ),
            (header::CONTENT_LENGTH, written.len.to_string()),
            (header::CACHE_CONTROL, "no-store".to_owned()),
            (
                header::HeaderName::from_static("x-export-rows"),
                written.rows.to_string(),
            ),
            (
                header::HeaderName::from_static("x-export-cut"),
                written.cut.to_string(),
            ),
            (
                header::HeaderName::from_static("x-export-cap"),
                cap.to_string(),
            ),
            (
                header::HeaderName::from_static("x-export-cut-by"),
                cut_by.unwrap_or("none").to_owned(),
            ),
        ],
        body,
    )
        .into_response()
}

/// The row count a cut file names: the row cap when that cut it, the rows it
/// holds when the byte cap did (`BI-27`), so "first N rows" is always true of
/// the file and the console's sentence stays right. `X-Export-Cap` carries
/// the same number.
pub(crate) fn cut_rows(written: &crate::export::Written, row_cap: u32) -> u32 {
    match written.cut_by(row_cap as usize) {
        Some("bytes") => u32::try_from(written.rows).unwrap_or(row_cap),
        _ => row_cap,
    }
}

/// `GET /api/dashboard/chart-export?chart=&format=&values=` — the whole result
/// of a tile as an Excel or CSV file (`BI-1`, D6).
///
/// The statement is the tile's own: a raw table's rows
/// ([`lakehouse_bi::builder::rows_page_sql`], up to
/// [`crate::export::EXPORT_ROW_CAP`] rows, also over a SQL source), or what
/// `GET /api/dashboard` runs for a grouped tile. Either is read through the
/// same role rewrite as a tile (`rewrite_sql_for_roles`), so masks and row
/// filters apply to the file. Rows are streamed from the engine into a file
/// on disk (`crate::export`), then the file is streamed to the client.
///
/// Needs `dashboard:read` and a role that is not switched off from
/// downloading (D7); is not offered to embeds or public links. Every download
/// is written to the audit trail before the file is returned, and an audit
/// store that cannot be written refuses the download (D8).
///
/// # Errors
///
/// 400 for a missing `chart`, an unknown `format`/`values`, a tile with no
/// data, bad filters or sort; with `format=png` see
/// [`crate::routes::pdf_export::export_chart_png`]; 403 when every role of the person is switched
/// off from downloading; 404 for an unknown tile; 422 when the role rewrite
/// refuses or the engine rejects the statement; 429 when two downloads are
/// already running in this process (`BI-34`, PR #527 review SHOULD-FIX 1);
/// 503 when the engine or the audit store is unavailable.
pub async fn chart_export(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Query(q): Query<ChartExportQuery>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    // BI-19 part D (plan D13): an image is made by the renderer, not by a row
    // stream, so it has its own path (and its own audit action).
    if q.format.as_deref() == Some("png") {
        return crate::routes::pdf_export::export_chart_png(&state, &principal, &q, &headers).await;
    }
    export_chart(
        &state,
        &principal,
        &q,
        "dashboard.chart_export",
        false,
        // `SEC-50` slice 2 M4: the download is the caller's own read, so it
        // is gated as the caller — with the request's headers.
        &crate::routes::query::StatementGate::clickhouse(
            &state,
            crate::routes::query::GateActor::Caller {
                principal: &principal,
                headers: &headers,
            },
        ),
    )
    .await
}

/// `GET /api/dashboard/table-export?chart=` — [`chart_export`] fixed to a raw
/// table, as CSV, with raw values (`BI-16` part A, T8).
///
/// # Errors
///
/// As [`chart_export`], including its 429 when two downloads are already
/// running in this process (`BI-34`); 400 also for a tile that is not a raw
/// table.
pub async fn table_export(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Query(q): Query<TableExportQuery>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    export_chart(
        &state,
        &principal,
        &q.into(),
        "dashboard.table_export",
        true,
        // `SEC-50` slice 2 M4: the download is the caller's own read, so it
        // is gated as the caller — with the request's headers.
        &crate::routes::query::StatementGate::clickhouse(
            &state,
            crate::routes::query::GateActor::Caller {
                principal: &principal,
                headers: &headers,
            },
        ),
    )
    .await
}

/// The tile a download is for and the statement that reads it, before the
/// role rewrite: found through the viewer's own reads (a tile in the trash or
/// in somebody else's personal space does not exist), refused when it holds
/// no data, or is not a raw table for the older route.
async fn export_tile_statement(
    state: &AppState,
    principal: &Principal,
    q: &ChartExportQuery,
    rows_only: bool,
) -> Result<TileStatement, ApiError> {
    let ch = &state.clickhouse;
    let chart_id = q
        .chart
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .ok_or_else(|| ApiError::BadRequest("chart is required".to_owned()))?;
    let viewer = viewer_for(state, principal).await?;
    let chart = store::list_stored_charts(ch, &viewer)
        .await
        .map_err(|err| classify_dashboard_ch_error(&err))?
        .into_iter()
        .find(|c| c.spec.id == chart_id)
        .ok_or_else(|| ApiError::NotFound("this tile does not exist".to_owned()))?;
    if chart.spec.kind.is_static() {
        return Err(ApiError::BadRequest(
            "this tile shows no data, so there is nothing to download".to_owned(),
        ));
    }
    let rows_mode = chart.def.tables.is_rows_mode(chart.spec.kind);
    if rows_only && !rows_mode {
        return Err(ApiError::BadRequest(
            "only a table in rows mode can be exported this way".to_owned(),
        ));
    }
    let dashboard_filters = parse_filters_param(q.filters.as_deref())?.unwrap_or_default();
    // BI-18 part C: a filter tied to another tab is not in this tile's file.
    let dashboard_filters = filters_for_chart_tab(ch, &chart, dashboard_filters).await;
    let time = crate::routes::settings::time_context(state).await?;
    let loaded = crate::routes::params::load(
        ch,
        &[],
        q.params.as_deref(),
        crate::routes::params::OnRefusal::Fail,
    )
    .await?;
    let time = time.with_params(loaded.values);
    let (statement, labels, filters_skipped) = if rows_mode {
        rows_export_statement(ch, &chart, q, dashboard_filters, &time).await?
    } else {
        let (statement, skipped) =
            grouped_export_statement(ch, (&viewer, &chart), q, &dashboard_filters, &time).await?;
        (statement, HashMap::new(), skipped)
    };
    // BI-5 review S4: a grouped file holds what the tile shows, so it runs under
    // the same limits the tile ran under. An unreadable setting leaves the text.
    let limits = crate::query_limits::QueryRun::current_or_detached()
        .limits()
        .await
        .ok();
    Ok(TileStatement {
        chart,
        statement: export_statement_settings(rows_mode, statement, limits.as_ref()),
        labels,
        filters_skipped,
    })
}

/// What a download reads: the tile, its statement, the header label of each
/// column, and whether an active dashboard filter did not apply to the tile's
/// data and was left out (`BI-28`).
struct TileStatement {
    chart: StoredChartSpec,
    statement: String,
    labels: HashMap<String, String>,
    filters_skipped: bool,
}

/// The statement as the download sends it. A raw table's rows lift a SQL
/// source's 2 000-row cap to the download's (D6); a grouped tile is the tile's own statement, run under
/// the caller's limits like the tile (`BI-5` review S4), because a grouped chart
/// exports its own result (feature decision 8; `BI-1` review fix (SHOULD-FIX) R4).
fn export_statement_settings(
    rows_mode: bool,
    statement: String,
    limits: Option<&crate::query_limits::TileLimits>,
) -> String {
    if rows_mode {
        lakehouse_bi::builder::with_export_settings(&statement, crate::export::EXPORT_ROW_CAP + 1)
    } else if let Some(limits) = limits {
        // The tile's own statement is run with these numbers (`try_run_spec_sql`).
        lakehouse_bi::builder::with_run_settings(
            &statement,
            limits.chart_rows.saturating_add(1),
            u32::try_from(limits.timeout_seconds()).unwrap_or(u32::MAX),
        )
    } else {
        statement
    }
}

/// One chart's file, written and not yet sent or recorded.
pub(crate) struct ChartFile {
    pub chart: StoredChartSpec,
    pub written: crate::export::Written,
    pub format: crate::export::FileFormat,
    pub values: crate::export::Values,
    /// An active dashboard filter did not apply to this tile's data, so the
    /// file is not narrowed by it (`BI-28`). The routes say so; see
    /// [`crate::export::FILTERS_NOT_APPLIED`].
    pub filters_skipped: bool,
}

/// Read the chart's rows as `principal` and write them to a file: the one
/// path the download routes and the scheduled report (`RPT-1`) share, so the
/// masks and row filters (`rewrite_sql_for_roles`), the caps and the formats
/// cannot differ between a download and an email.
///
/// The caller has checked that the person may download (the routes call
/// `require_download`, the runner checks the owner's rights) and records the
/// audit entry before the file is handed over.
///
/// This does not take a download slot (`BI-34`, plan D5 decision 5): the
/// routes take one in [`take_export_slot`] before they call it, and a
/// scheduled report never does, so a send is never refused for concurrency.
/// The report has the byte cap, the engine's time and memory limits like any
/// download.
///
/// # Errors
///
/// As [`chart_export`].
pub(crate) async fn build_chart_file(
    state: &AppState,
    principal: &Principal,
    q: &ChartExportQuery,
    rows_only: bool,
    gate: &crate::routes::query::StatementGate<'_>,
) -> Result<ChartFile, ApiError> {
    use crate::export::{FileFormat, Values};

    let format = q
        .format
        .as_deref()
        .map_or(Some(FileFormat::Csv), FileFormat::parse)
        .ok_or_else(|| ApiError::BadRequest("format must be xlsx or csv.".to_owned()))?;
    let values = q
        .values
        .as_deref()
        .map_or(Some(Values::Formatted), Values::parse)
        .ok_or_else(|| ApiError::BadRequest("values must be formatted or raw.".to_owned()))?;
    let TileStatement {
        chart,
        statement,
        labels,
        filters_skipped,
    } = export_tile_statement(state, principal, q, rows_only).await?;

    let placeholders = crate::sql_rewrite::PlaceholderValues {
        principal_id: Some(principal.id.uuid().to_string()),
        principal_tenant_ids: principal
            .tenant_ids
            .iter()
            .map(ToString::to_string)
            .collect(),
    };
    let obligations = PolicyEngineObligations::from_state(state);
    // `SEC-50` slice 2 M4: the tenant gate runs BEFORE the rewrite, so a
    // download of a table the caller may not read is refused before the
    // engine is asked about it at all.
    gate.check(&statement).await?;
    let rewritten = crate::policy_engine::rewrite_sql_for_roles(
        &statement,
        &sqlparser::dialect::ClickHouseDialect {},
        crate::sql_rewrite::Engine::ClickHouse,
        &principal.role_names,
        &placeholders,
        &obligations,
    )
    .await
    // GOV-7 D5: one mapping for every refusal (BI-16 C3's `RegionOf`
    // sentence is inside it), so a hidden table answers 404.
    .map_err(|err| crate::routes::support::enforcement_refusal(&statement, &err))?;
    // BI-27 (plan D3): the engine stops the statement at its own time limit,
    // also over a mart, which carries no limit in its text. A statement-level
    // `SETTINGS` (a SQL source's, a grouped tile's) still wins.
    let options = lakehouse_clickhouse::QueryOptions {
        max_execution_time: Some(crate::export::EXPORT_ENGINE_TIME),
        // BI-34 (plan D3): the engine's own memory limit for the statement.
        max_memory_usage: Some(crate::export::EXPORT_MEMORY_BYTES),
        ..lakehouse_clickhouse::QueryOptions::default()
    };
    let mut stream = state
        .clickhouse
        .query_stream_with_options(&rewritten, crate::export::EXPORT_TIMEOUT, &options)
        .await
        .map_err(|err| classify_dashboard_ch_error(&err))?;
    let (labels, formats) =
        export_labels_and_formats(&chart, labels, stream.names(), stream.types());
    let locale = crate::routes::settings::format_settings(state)
        .await?
        .number_locale;
    let written = crate::export::write_export_with_byte_cap(
        &mut stream,
        &crate::export::ExportOptions {
            format,
            values,
            cap: crate::export::EXPORT_ROW_CAP as usize,
            locale: &locale,
            labels: &labels,
            formats: &formats,
            note: filters_skipped.then_some(crate::export::FILTERS_NOT_APPLIED),
        },
        Some(crate::export::EXPORT_BYTE_CAP),
    )
    .await
    .map_err(|err| super::export_failure(&DASHBOARD_QUERY, &err))?;
    Ok(ChartFile {
        chart,
        written,
        format,
        values,
        filters_skipped,
    })
}

/// One of the process's download slots, or the 429 a person is told
/// (`BI-34`, plan D3). Try-acquire: a download that cannot start now is
/// refused with a fixed sentence, it does not queue behind a long one.
fn take_export_slot(
    slots: &std::sync::Arc<tokio::sync::Semaphore>,
) -> Result<tokio::sync::OwnedSemaphorePermit, ApiError> {
    slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::TooManyRequests {
            message: crate::export::EXPORT_BUSY.to_owned(),
            retry_after_secs: 10,
        })
}

async fn export_chart(
    state: &AppState,
    principal: &Principal,
    q: &ChartExportQuery,
    action: &'static str,
    rows_only: bool,
    gate: &crate::routes::query::StatementGate<'_>,
) -> ApiResult<Response> {
    crate::routes::settings::require_download(state, principal).await?;
    // Held until the file is written; the stream to the client that follows
    // reads a file on disk and holds no memory on the engine.
    let _slot = take_export_slot(&state.export_slots)?;
    let ChartFile {
        chart,
        written,
        format,
        values,
        filters_skipped,
    } = build_chart_file(state, principal, q, rows_only, gate).await?;
    let cap = crate::export::EXPORT_ROW_CAP;
    let cut_by = written.cut_by(cap as usize);

    record_export_audit(
        state,
        principal,
        &chart,
        &ExportOutcome {
            action,
            rows: written.rows,
            cut: written.cut,
            cut_by,
            cap,
            format,
            values,
            filters_skipped,
        },
    )
    .await?;

    let shown = cut_rows(&written, cap);
    let file_name = export_file_name(
        &chart.spec.title,
        format.extension(),
        (written.cut.then_some(shown), filters_skipped),
    );
    let mut response = export_response(written, &file_name, format, (shown, cut_by));
    if filters_skipped {
        response.headers_mut().insert(
            header::HeaderName::from_static("x-export-note"),
            header::HeaderValue::from_static(crate::export::FILTERS_NOT_APPLIED),
        );
    }
    Ok(response)
}

// ── /api/dashboard/values ───────────────────────────────────────────────

/// Query parameters for `GET /api/dashboard/values`.
#[derive(Debug, Default, Deserialize)]
pub struct ValuesQuery {
    #[serde(default)]
    column: Option<String>,
    /// Case-insensitive substring to look for in the values.
    #[serde(default)]
    q: Option<String>,
    /// Read the values from the relations this board's charts read, SQL
    /// sources included. Absent: every `serving` mart with the column.
    #[serde(default)]
    board: Option<String>,
    /// QA `LH-BI-6-01` (`BI-47`, plan D8): the chart's own mart — the values
    /// are read from this mart (with `joins`) and from nothing else, and
    /// `board` is then ignored. Naming it needs `dashboard:read` (`D9`).
    #[serde(default)]
    mart: Option<String>,
    /// With `mart`: the chart's joins as a JSON list (`BI-7`), so the values
    /// are read from the flat relation the chart reads, not the mart alone.
    #[serde(default)]
    joins: Option<String>,
    /// The id of the saved SQL source the chart reads (`D8`): the values are
    /// read from that source and from nothing else; `board` is then ignored.
    /// Naming it needs `dashboard:read` (`D9`).
    #[serde(default)]
    source: Option<String>,
    /// The dashboard's other active filters (JSON list), applied to every
    /// relation that has their column so the list narrows — with `board`, and
    /// with the chart's own `mart`/`source` too; the filter on `column`
    /// itself is ignored.
    #[serde(default)]
    filters: Option<String>,
}

impl ValuesQuery {
    /// The query of a signed embed's dropdown (`BI-26` plan D5): `column` over
    /// the relations `board`'s charts read, narrowed by `filters` (JSON list).
    pub(crate) fn for_board(column: &str, board: &str, filters: String) -> Self {
        Self {
            column: Some(column.to_owned()),
            q: None,
            board: Some(board.to_owned()),
            mart: None,
            joins: None,
            source: None,
            filters: Some(filters),
        }
    }
}

/// Values a list returns at most; one more is fetched to know whether the
/// list was cut.
const VALUES_LIMIT: usize = 200;
/// The most values a signed embed's dropdown lists (`BI-26` plan D5).
pub(crate) const EMBED_VALUES_LIMIT: usize = 1_000;
/// Longest search text, in characters.
const VALUES_SEARCH_MAX_CHARS: usize = 200;

/// `GET /api/dashboard/values?column=` — the distinct values of `column`
/// (the dashboard filter picker): across every `serving` mart that has it,
/// with `board` across the relations that board's charts read, and with
/// `mart` (and its `joins`) or `source` across that one chart's own relation
/// and nothing else (`BI-47`, QA `LH-BI-6-01`). Naming a mart or a source needs
/// `dashboard:read`, and a mart the caller's roles hide is a 404.
///
/// Unlike `/fields` (schema metadata only), this reads DATA, so it goes
/// through `policy_engine::rewrite_sql_for_roles` for the caller's roles
/// like the tiles do: a masked column's values, or rows a row filter hides,
/// used to be listed here in the clear (plan §8 item 3). The search text and
/// the linked filters are part of the statement that is rewritten, so they
/// compare against the masked value, never the clear one. `ClickHouse`
/// errors are classified, never forwarded.
pub async fn values(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Query(q): Query<ValuesQuery>,
    headers: HeaderMap,
) -> ApiResult<ApiJson<Value>> {
    // BI-19 part B1 (plan D8): the entry check and the caller's rules first.
    let viewer = viewer_for(&state, &principal).await?;
    // QA `LH-BI-6-01` (`BI-47`, plan D9): naming a mart or a SQL source reads
    // that relation's data, so it needs `dashboard:read` — refused before
    // anything is read, whatever `board` says (fail closed).
    let own_mart = q.mart.as_deref().map(str::trim).filter(|m| !m.is_empty());
    let own_source = q.source.as_deref().map(str::trim).filter(|s| !s.is_empty());
    if (own_mart.is_some() || own_source.is_some()) && !principal.has("dashboard:read") {
        return Err(ApiError::PermissionDenied("dashboard:read".to_owned()).into());
    }
    // `GOV-7` D6: the mart and every table its joins name are checked against
    // the caller's roles before any value is read, as `/fields` does — one
    // parse and one check (`checked_joins`), and the parsed list goes on to the
    // read (`QA LH-BI-6-01` review round 1, R10).
    let own_joins = match own_mart {
        Some(mart) => {
            let access = crate::routes::catalog::table_access_for(&state, &principal).await?;
            checked_joins(&access, mart, q.joins.as_deref())?
        }
        None => Vec::new(),
    };
    // BI-19 B1 review R4: without `board` this lists the values of any mart or
    // SQL source, so somebody who holds only a rule must name a dashboard the
    // resolved viewer sees (404 like an unknown one otherwise; the built-in
    // board and `all` need a starting point, hence `dashboard:read`).
    if !principal.has("dashboard:read") {
        let board = q
            .board
            .as_deref()
            .map(str::trim)
            .filter(|b| !b.is_empty() && *b != "all" && *b != store::DEFAULT_BOARD_ID)
            .ok_or_else(|| ApiError::PermissionDenied("dashboard:read".to_owned()))?;
        let seen = store::get_board(&state.clickhouse, board, &viewer)
            .await
            .map_err(|err| classify_dashboard_ch_error(&err))?;
        if seen.is_none() {
            return Err(ApiError::NotFound(
                crate::routes::dashboard_organise::BOARD_NOT_FOUND.to_owned(),
            )
            .into());
        }
    }
    let placeholders = crate::sql_rewrite::PlaceholderValues {
        principal_id: Some(principal.id.uuid().to_string()),
        principal_tenant_ids: principal
            .tenant_ids
            .iter()
            .map(ToString::to_string)
            .collect(),
    };
    let obligations = PolicyEngineObligations::new(state.pg.as_deref(), &state.clickhouse);
    let time = crate::routes::settings::time_context(&state).await?;
    values_for_roles(
        &state.clickhouse,
        q,
        &own_joins,
        (&principal.role_names, &viewer),
        &placeholders,
        &obligations,
        &time,
        // `SEC-50` slice 2 M4/M9: the values are the caller's own read, so
        // they are gated as the caller — with the request's headers.
        &crate::routes::query::StatementGate::clickhouse(
            &state,
            crate::routes::query::GateActor::Caller {
                principal: &principal,
                headers: &headers,
            },
        ),
    )
    .await
    .map(ApiJson)
    .map_err(Into::into)
}

/// `SELECT DISTINCT toString(column) AS v FROM <from> [WHERE ...]`, with the
/// search text and the relation's applicable filter predicates.
fn values_select(
    column: &str,
    from: &str,
    search: Option<&str>,
    mut predicates: Vec<String>,
    other_columns: &[String],
) -> String {
    if let Some(text) = search {
        predicates.push(format!(
            "positionCaseInsensitiveUTF8(toString({column}), {}) > 0",
            lakehouse_core::ident::SqlLiteral::from(text)
        ));
    }
    if predicates.is_empty() {
        return format!("SELECT DISTINCT toString({column}) AS v FROM {from}");
    }
    let where_sql = predicates.join(" AND ");
    // BI-18·A review BLOCKER 1: the output is aliased `v`, so a predicate on
    // a column that is itself named `v` would resolve to the alias in WHERE.
    // Only then are the predicates applied in an inner relation.
    let reads_v = column == "v" || other_columns.iter().any(|c| c == "v");
    if reads_v {
        return format!(
            "SELECT DISTINCT toString({column}) AS v FROM (SELECT * FROM {from} WHERE {where_sql}) AS flt"
        );
    }
    format!("SELECT DISTINCT toString({column}) AS v FROM {from} WHERE {where_sql}")
}

/// The statement over every relation's `SELECT`, fetching one value more
/// than `limit` so the caller can tell the list was cut.
fn values_statement(selects: &[String], settings: &str, limit: usize) -> String {
    let union = selects.join(" UNION DISTINCT ");
    format!(
        "SELECT v FROM ({union}) WHERE v != '' ORDER BY v LIMIT {}{settings}",
        limit + 1
    )
}

/// The relation one value list reads (`BI-47`, plan D8), and how the union
/// of several of them names it.
struct ValueRelation {
    /// Tells this relation apart from another chart's in the union.
    key: String,
    /// The `FROM` of the picker's `SELECT`.
    from: String,
    /// The relation's columns, for "does it have the column" and for the
    /// filter predicates.
    cols: RelationColumns,
}

/// Whose relation a value list reads: the chart's saved SQL source or its
/// mart with its joins.
enum ValueOwner<'a> {
    /// A saved SQL source, through the gate a tile's source passed.
    Source(&'a lakehouse_bi::sources::SqlSource),
    /// A mart, read as `serving.<mart>` with the chart's joins (`BI-7`).
    Mart {
        /// The mart name, with or without the `serving.` prefix.
        mart: &'a str,
        /// The chart's joins, already parsed.
        joins: &'a [lakehouse_bi::joins::JoinSpec],
    },
}

/// The relation a value list reads for a chart's own definition (`BI-47`, plan
/// D8; QA `LH-BI-6-01`) — the single owner of that decision, for the board's
/// loop and for the chart's own `mart`/`source` branch alike.
///
/// A source goes through the same `check_sql_source` gate a tile's source
/// passed when it was saved and is wrapped as the tile wraps it
/// ([`lakehouse_bi::builder::Relation::render`]), so the later role rewrite
/// governs it identically. A mart is read as `serving.<mart>`, its joins
/// included, and `None` when that relation has no column of its own (a mart
/// the store does not list).
///
/// # Errors
///
/// `BadRequest("invalid mart")` or the join planner's own sentence, the
/// shapes `/fields` refuses; the board's loop skips those charts.
fn value_relation(
    owner: &ValueOwner<'_>,
    mart_cols: &HashMap<String, RelationColumns>,
) -> Result<Option<ValueRelation>, ApiError> {
    match owner {
        ValueOwner::Source(source) => {
            let sql = check_sql_source(&source.sql)
                .map_err(|refusal| ApiError::BadRequest(refusal.message().to_owned()))?;
            Ok(Some(ValueRelation {
                key: format!("s:{}", source.id),
                from: lakehouse_bi::builder::Relation::Sql(sql).render(),
                cols: source.column_kinds(),
            }))
        }
        ValueOwner::Mart { mart, joins } => {
            let base = mart.strip_prefix("serving.").unwrap_or(mart);
            let ident = lakehouse_core::ident::Ident::new(base.to_owned())
                .map_err(|_| ApiError::BadRequest("invalid mart".to_owned()))?;
            let joined = lakehouse_bi::joins::chart_relation(&ident, joins, mart_cols)
                .map_err(ApiError::BadRequest)?;
            if joined.cols.is_empty() {
                return Ok(None);
            }
            let joins_key = serde_json::to_string(joins).unwrap_or_default();
            Ok(Some(ValueRelation {
                key: format!("m:{mart}:{joins_key}"),
                from: joined.from.render(),
                cols: joined.cols,
            }))
        }
    }
}

/// The relations a board's charts read that have `column`, as `SELECT`s for
/// [`values_statement`], and whether one is a SQL source (which brings the
/// source `SETTINGS` caps along). Each chart's relation comes from
/// [`value_relation`]; a source the gate refuses is left out, never run.
async fn board_value_selects(
    ch: &ChClient,
    board: &str,
    (column, search): (&str, Option<&str>),
    other_filters: &[FilterDef],
    (time, viewer): (&TimeContext, &Viewer),
) -> Result<(Vec<String>, bool), ApiError> {
    let charts = store::list_stored_charts(ch, viewer)
        .await
        .map_err(|err| classify_dashboard_ch_error(&err))?;
    let on_board: Vec<&StoredChartSpec> = charts
        .iter()
        .filter(|c| board == "all" || c.board == board)
        .filter(|c| !c.spec.kind.is_static())
        .collect();
    let mart_cols = mart_columns(ch)
        .await
        .map_err(|err| classify_dashboard_ch_error(&err))?;
    let sources = sources_for(ch, on_board.iter().copied())
        .await
        .map_err(|err| classify_dashboard_ch_error(&err))?;

    let mut selects = Vec::new();
    let mut has_source = false;
    let mut seen: HashSet<String> = HashSet::new();
    for c in on_board {
        let owner = match c.def.sql_source.as_deref() {
            Some(id) => match sources.get(id) {
                Some(source) => ValueOwner::Source(source),
                None => continue,
            },
            // BI-7: a joined chart's values come from its flat relation.
            None => ValueOwner::Mart {
                mart: c.def.mart.as_str(),
                joins: c.def.shape.joins_list(),
            },
        };
        let Some(relation) = value_relation(&owner, &mart_cols).ok().flatten() else {
            continue;
        };
        if !relation.cols.contains_key(column) || !seen.insert(relation.key) {
            continue;
        }
        has_source |= c.def.sql_source.is_some();
        let outcome =
            lakehouse_bi::builder::filter_predicates(&relation.cols, &[], other_filters, time);
        selects.push(values_select(
            column,
            &relation.from,
            search,
            outcome.predicates,
            &outcome.columns,
        ));
    }
    Ok((selects, has_source))
}

/// The one `SELECT` of a value list read from a chart's own relation (`BI-47`,
/// plan D8; QA `LH-BI-6-01`), and the `SETTINGS` text it needs, or `None` when
/// the relation is unknown or has no such column (the answer is then the empty
/// list).
///
/// `mart`/`source` are the picker's own parameters and `joins` is that mart's
/// list, already parsed and checked against the caller's roles by
/// [`checked_joins`] (`QA LH-BI-6-01` review round 1, R10); `source` is looked
/// up through [`crate::routes::dashboard_sources::visible_source`], the one
/// visibility check (`BI-19` B2).
///
/// # Errors
///
/// 404 for a source that does not exist or sits in a folder the caller cannot
/// see, or a mart name that is not an identifier (400);
/// [`classify_dashboard_ch_error`] for a store failure.
async fn own_value_selects(
    ch: &ChClient,
    (mart, source, joins): (Option<&str>, Option<&str>, &[lakehouse_bi::joins::JoinSpec]),
    (column, search): (&str, Option<&str>),
    other_filters: Vec<FilterDef>,
    (viewer, time): (&Viewer, &TimeContext),
) -> Result<Option<(String, &'static str)>, ApiError> {
    let relation = if let Some(id) = source {
        let source = crate::routes::dashboard_sources::visible_source(ch, viewer, id).await?;
        value_relation(&ValueOwner::Source(&source), &HashMap::new())?
    } else {
        let mart = mart.unwrap_or_default();
        let mart_cols = mart_columns(ch)
            .await
            .map_err(|err| classify_dashboard_ch_error(&err))?;
        value_relation(&ValueOwner::Mart { mart, joins }, &mart_cols)?
    };
    let Some(relation) = relation.filter(|relation| relation.cols.contains_key(column)) else {
        return Ok(None);
    };
    let others: Vec<FilterDef> = other_filters
        .into_iter()
        .filter(|f| f.column != column)
        .collect();
    let outcome = lakehouse_bi::builder::filter_predicates(&relation.cols, &[], &others, time);
    let settings = if source.is_some() {
        lakehouse_bi::builder::SQL_SOURCE_SETTINGS
    } else {
        ""
    };
    Ok(Some((
        values_select(
            column,
            &relation.from,
            search,
            outcome.predicates,
            &outcome.columns,
        ),
        settings,
    )))
}

/// [`values`]' body, taking roles and placeholders explicitly so the
/// enforcement path can be tested against a mock `ClickHouse` and a real
/// policy row.
///
/// `joins` is the mart's list, already parsed and checked by [`checked_joins`]
/// in the handler (`QA LH-BI-6-01` review round 1, R10); empty for every other
/// branch.
async fn values_for_roles(
    ch: &ChClient,
    q: ValuesQuery,
    joins: &[lakehouse_bi::joins::JoinSpec],
    (roles, viewer): (&[String], &Viewer),
    placeholders: &crate::sql_rewrite::PlaceholderValues,
    obligations: &PolicyEngineObligations<'_>,
    time: &TimeContext,
    gate: &crate::routes::query::StatementGate<'_>,
) -> Result<Value, ApiError> {
    values_with_limit(
        ch,
        q,
        joins,
        (roles, viewer),
        (placeholders, obligations, time),
        VALUES_LIMIT,
        gate,
    )
    .await
}

/// [`values_for_roles`] with the list's limit chosen by the caller: the
/// dashboard's picker lists 200, a signed embed's dropdown 1,000 (`BI-26`).
pub(crate) async fn values_with_limit(
    ch: &ChClient,
    q: ValuesQuery,
    joins: &[lakehouse_bi::joins::JoinSpec],
    (roles, viewer): (&[String], &Viewer),
    (placeholders, obligations, time): (
        &crate::sql_rewrite::PlaceholderValues,
        &PolicyEngineObligations<'_>,
        &TimeContext,
    ),
    limit: usize,
    gate: &crate::routes::query::StatementGate<'_>,
) -> Result<Value, ApiError> {
    let column = strip_non_ident(q.column.as_deref().unwrap_or(""));
    if column.is_empty() {
        return Err(ApiError::BadRequest("column is required".to_owned()));
    }
    let search = q.q.as_deref().map(str::trim).filter(|t| !t.is_empty());
    if search.is_some_and(|t| t.chars().count() > VALUES_SEARCH_MAX_CHARS) {
        return Err(ApiError::BadRequest(format!(
            "q is at most {VALUES_SEARCH_MAX_CHARS} characters"
        )));
    }
    let linked = parse_filters_param(q.filters.as_deref())?.unwrap_or_default();
    let empty = || json!({ "column": column, "values": Vec::<String>::new(), "truncated": false });

    // QA `LH-BI-6-01` (`BI-47`, plan D8): with a mart or a source the list
    // comes from that chart's own relation and from nothing else; `board` is
    // not read in this branch. The filters narrow it as on a board.
    let own_mart = q.mart.as_deref().map(str::trim).filter(|m| !m.is_empty());
    let own_source = q.source.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let (selects, settings) = if own_mart.is_some() || own_source.is_some() {
        let others: Vec<FilterDef> = linked.into_iter().filter(|f| f.column != column).collect();
        let own = own_value_selects(
            ch,
            (own_mart, own_source, joins),
            (&column, search),
            others,
            (viewer, time),
        )
        .await?;
        // An unknown/empty relation, or one without that column, lists
        // nothing: a list read from somewhere else would be a lie.
        let Some((select, settings)) = own else {
            return Ok(empty());
        };
        (vec![select], settings)
    } else if let Some(board) = q.board.as_deref().filter(|b| !b.is_empty()) {
        let others: Vec<FilterDef> = linked.into_iter().filter(|f| f.column != column).collect();
        let (selects, has_source) =
            board_value_selects(ch, board, (&column, search), &others, (time, viewer)).await?;
        let settings = if has_source {
            lakehouse_bi::builder::SQL_SOURCE_SETTINGS
        } else {
            ""
        };
        (selects, settings)
    } else {
        let marts_sql = format!(
            "SELECT table FROM system.columns WHERE database='serving' AND name='{column}' AND \
             table NOT LIKE '%\\_baru'"
        );
        let marts = ch
            .rows(&marts_sql, None)
            .await
            .map_err(|err| classify_dashboard_ch_error(&err))?;
        let selects = marts
            .iter()
            .map(|m| {
                let table = strip_non_ident(m.get("table").and_then(Value::as_str).unwrap_or(""));
                values_select(
                    &column,
                    &format!("serving.{table}"),
                    search,
                    Vec::new(),
                    &[],
                )
            })
            .collect();
        (selects, "")
    };
    if selects.is_empty() {
        return Ok(empty());
    }
    let sql = values_statement(&selects, settings, limit);
    // `SEC-50` slice 2 M9: the FINAL statement is the gated one — it names
    // every `serving.*` table it reads, so the gate sees them all. The table
    // names the `system.columns` read found never reach the response when
    // the statement is refused.
    gate.check(&sql).await?;
    let rewritten = crate::policy_engine::rewrite_sql_for_roles(
        &sql,
        &sqlparser::dialect::ClickHouseDialect {},
        crate::sql_rewrite::Engine::ClickHouse,
        roles,
        placeholders,
        obligations,
    )
    .await
    // BI-16 C3 review S6 (as in `run_records`); GOV-7 D5: one mapping.
    .map_err(|err| crate::routes::support::enforcement_refusal(&sql, &err))?;
    let rows = ch
        .rows(&rewritten, None)
        .await
        .map_err(|err| classify_dashboard_ch_error(&err))?;
    let mut values: Vec<String> = rows
        .iter()
        .filter_map(|r| r.get("v").and_then(Value::as_str).map(ToOwned::to_owned))
        .collect();
    let truncated = values.len() > limit;
    values.truncate(limit);
    Ok(json!({ "column": column, "values": values, "truncated": truncated }))
}

// ── /api/dashboard/export ───────────────────────────────────────────────

/// Query of `GET /api/dashboard/export`.
#[derive(Debug, Default, Deserialize)]
pub struct ExportQuery {
    /// `yaml` (default: every dashboard) or `file` (one dashboard as a JSON
    /// file, `BI-19` part D).
    #[serde(default)]
    format: Option<String>,
    /// The dashboard, with `format=file`.
    #[serde(default)]
    board: Option<String>,
}

/// `GET /api/dashboard/export` — every board + stored chart, as a minimal
/// hand-rolled `YAML` document. The only non-`JSON` response in this crate:
/// returned directly as `text/yaml`, bypassing [`ApiJson`].
///
/// # Errors
///
/// 500 (`ApiError::Internal`) if either `ClickHouse` listing fails.
pub async fn export(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Query(q): Query<ExportQuery>,
) -> ApiResult<Response> {
    // BI-19 part D (plan D14): `format=file` is one dashboard as a JSON file.
    match q.format.as_deref() {
        // BI-19 Q-D1 (owner decision 2026-10-27): the YAML export is a
        // download like the file, so it follows the per-role switch (BI-1).
        None | Some("" | "yaml") => {
            crate::routes::settings::require_download(&state, &principal).await?;
        }
        Some("file") => {
            return crate::routes::dashboard_file::export_file(
                &state,
                &principal,
                q.board.as_deref(),
            )
            .await;
        }
        Some(_) => {
            return Err(ApiError::BadRequest("format must be yaml or file.".to_owned()).into());
        }
    }
    // The file is the caller's view of the dashboards: no deleted board or
    // chart, and no other user's personal space (BI-18 part C, part 2).
    let viewer = viewer_for(&state, &principal).await?;
    let (charts, boards, default_row) = tokio::try_join!(
        store::list_stored_charts(&state.clickhouse, &viewer),
        store::list_boards(&state.clickhouse, &viewer),
        store::get_board(&state.clickhouse, store::DEFAULT_BOARD_ID, &viewer)
    )
    .map_err(|err| {
        upstream_error::ch_error_as(
            &upstream_error::DATABASE,
            &err,
            upstream_error::FailedAs::Internal,
        )
    })?;

    let mut out = String::new();
    out.push_str("# RantAI Lakehouse — dashboard as code\n");
    out.push_str("# boards & chart specs, exported from console.bi_chart\n\n");
    out.push_str("boards:\n");
    // The built-in board is part of the starting point (BI-19 part B1), and
    // GOV-17 hides it in full when one of its data dependencies is unreadable.
    if viewer.sees_builtin_board() {
        out.push_str(&yaml_board(
            store::DEFAULT_BOARD_ID,
            "Main",
            default_row.as_ref().and_then(|b| b.layout.as_ref()),
            default_row.as_ref().and_then(|b| b.params.as_deref()),
        ));
    }
    for b in &boards {
        out.push_str(&yaml_board(
            &b.id,
            &b.name,
            b.layout.as_ref(),
            b.params.as_deref(),
        ));
        // BI-18 part C: a board's tabs, after its other keys.
        if let Some(tabs) = b.tabs.as_deref().filter(|t| !t.is_empty()) {
            let rendered = tabs
                .iter()
                .map(|t| serde_json::to_string(t).unwrap_or_default())
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str("    tabs: [");
            out.push_str(&rendered);
            out.push_str("]\n");
        }
    }
    out.push('\n');
    out.push_str("charts:\n");
    for c in &charts {
        out.push_str(&yaml_chart(c));
        out.push('\n');
    }

    let mut response = out.into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/yaml; charset=utf-8"),
    );
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        header::HeaderValue::from_static("attachment; filename=\"dashboards.yaml\""),
    );
    Ok(response)
}

/// `/^[\w.\-/]+$/.test(s) ? s : JSON.stringify(s)` — bare if it's a
/// "plain" token, quoted (`JSON.stringify`) otherwise. `~` for
/// null/undefined; numbers/booleans render as-is.
fn yaml_value(v: &Value) -> String {
    match v {
        Value::Null => "~".to_owned(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        other => {
            let s = match other {
                Value::String(s) => s.clone(),
                _ => other.to_string(),
            };
            let plain = !s.is_empty()
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | '/'));
            if plain {
                s
            } else {
                serde_json::to_string(&s).unwrap_or(s)
            }
        }
    }
}

fn yaml_board(
    id: &str,
    name: &str,
    layout: Option<&LayoutMap>,
    params: Option<&[lakehouse_bi::params::BoardParam]>,
) -> String {
    let mut lines = vec![
        format!("  - id: {id}"),
        format!("    name: {}", yaml_value(&json!(name))),
    ];
    // BI-11: the parameters the board shows, with their saved values; only
    // when it shows any, so the exported shape of every earlier board is the
    // same.
    if let Some(list) = params.filter(|p| !p.is_empty()) {
        let rendered = list
            .iter()
            .map(|p| serde_json::to_string(p).unwrap_or_default())
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("    params: [{rendered}]"));
    }
    if let Some(layout) = layout
        && !layout.is_empty()
    {
        lines.push("    layout:".to_owned());
        for (cid, bx) in layout {
            // BI-18 part C: the tab only when the tile names one, so the
            // line of a board saved before tabs is unchanged.
            let tab = bx
                .tab
                .as_deref()
                .map_or_else(String::new, |t| format!(", tab: {}", yaml_value(&json!(t))));
            lines.push(format!(
                "      {cid}: {{ x: {}, y: {}, w: {}, h: {}{tab} }}",
                bx.x, bx.y, bx.w, bx.h
            ));
        }
    }
    lines.join("\n") + "\n"
}

/// Renders `n` the way `JSON.stringify` renders a JS `number`: a
/// whole-valued float becomes the bare integer (`3000000`, not
/// `3000000.0`, which is what `serde_json`'s own `Value::Number` `Display`
/// gives an `f64`-backed number — verified directly, not assumed).
fn js_number(n: f64) -> Value {
    #[allow(clippy::cast_possible_truncation)]
    if n.is_finite() && n.fract() == 0.0 && n.abs() < 1e15 {
        json!(n as i64)
    } else {
        json!(n)
    }
}

fn yaml_chart(c: &StoredChartSpec) -> String {
    let mut lines = vec![
        format!("- id: {}", c.spec.id),
        format!("  board: {}", yaml_value(&json!(c.board))),
    ];
    for (k, val) in chart_def_fields(&c.def) {
        match &val {
            Value::Null => {}
            Value::Array(items) => {
                // BI-16 part A: a pivot's `values` are objects. Compact JSON
                // is a valid YAML flow mapping, so they are written as is.
                let rendered = items
                    .iter()
                    .map(|i| match i {
                        Value::Object(_) => i.to_string(),
                        _ => yaml_value(i),
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                lines.push(format!("  {k}: [{rendered}]"));
            }
            Value::Object(_) => lines.push(format!("  {k}: {val}")),
            other => lines.push(format!("  {k}: {}", yaml_value(other))),
        }
    }
    lines.join("\n")
}

/// `def`'s field order, mirroring the `TypeScript` object-literal
/// construction order in `bi-store.ts::specFromInput` — NOT `ChartInput`'s
/// Rust struct declaration order, which the TS deliberately does not
/// follow. Each `kind` branch there builds its own literal with its own key
/// order (`mart` comes before `kind` for charts/tables, but after it for
/// text/kpi/gauge), and `dashboard-export`'s captured corpus — taken from a
/// live, TS-created board — reflects that exact order. Iterating
/// `serde_json::to_value(def)` instead would silently reorder every field
/// to match declaration order and fail parity nondeterministically (`kind`
/// vs `mart`, `caption` vs `span`/`board`, ...).
fn chart_def_fields(def: &ChartInput) -> Vec<(&'static str, Value)> {
    let mut out: Vec<(&'static str, Value)> = Vec::new();
    match def.kind {
        ChartKind::Text => {
            out.push(("title", json!(def.title)));
            out.push(("kind", json!(def.kind)));
            out.push(("mart", json!(def.mart)));
            out.push(("dimension", slot_json(&def.dimension)));
            out.push(("measures", json!(def.measures)));
            if let Some(text) = &def.text {
                out.push(("text", json!(text)));
            }
            if let Some(span) = def.span {
                out.push(("span", json!(span)));
            }
            if let Some(board) = &def.board {
                out.push(("board", json!(board)));
            }
        }
        ChartKind::Kpi | ChartKind::Gauge => {
            out.push(("title", json!(def.title)));
            out.push(("kind", json!(def.kind)));
            out.push(("mart", json!(def.mart)));
            out.push(("dimension", slot_json(&def.dimension)));
            out.push(("measures", json!(def.measures)));
            if let Some(aggregate) = &def.aggregate {
                out.push(("aggregate", json!(aggregate)));
            }
            if let Some(caption) = &def.caption {
                out.push(("caption", json!(caption)));
            }
            if let Some(target) = def.target {
                out.push(("target", js_number(target)));
            }
            push_table_fields(def, &mut out);
            push_shape_fields(def, &mut out);
            if let Some(span) = def.span {
                out.push(("span", json!(span)));
            }
            if let Some(board) = &def.board {
                out.push(("board", json!(board)));
            }
        }
        _ => {
            out.push(("title", json!(def.title)));
            if let Some(subtitle) = &def.subtitle {
                out.push(("subtitle", json!(subtitle)));
            }
            out.push(("mart", json!(def.mart)));
            out.push(("kind", json!(def.kind)));
            out.push(("dimension", slot_json(&def.dimension)));
            out.push(("measures", json!(def.measures)));
            if let Some(breakdown) = &def.breakdown {
                out.push(("breakdown", slot_json(breakdown)));
            }
            // Map kinds only; `None` for every other chart, so the exported
            // shape of existing charts does not change.
            if let Some(map) = &def.map {
                out.push(("map", json!(map)));
            }
            if let Some(lat) = &def.lat {
                out.push(("lat", json!(lat)));
            }
            if let Some(lon) = &def.lon {
                out.push(("lon", json!(lon)));
            }
            if let Some(aggregate) = &def.aggregate {
                out.push(("aggregate", json!(aggregate)));
            }
            if let Some(limit) = &def.limit {
                out.push(("limit", json!(limit)));
            }
            if let Some(order) = &def.order {
                out.push(("order", json!(order)));
            }
            // BI-9: only grained charts, so the exported shape of every
            // earlier chart does not change.
            if let Some(grain) = &def.grain {
                out.push(("grain", json!(grain)));
            }
            push_table_fields(def, &mut out);
            push_type_fields(def, &mut out);
            push_shape_fields(def, &mut out);
            if let Some(span) = def.span {
                out.push(("span", json!(span)));
            }
            if let Some(board) = &def.board {
                out.push(("board", json!(board)));
            }
        }
    }
    out
}

/// The `BI-6` fields of a definition (the chart's own filters, sort, "Other",
/// groupings, steps) and the `BI-7` joins, present only on the charts that carry them. A measure's own
/// aggregate is part of `measures`, which is always listed.
/// A column slot as the export writes it: the text, or `{ "param": name }`
/// when a parameter stands for the column (`BI-11`).
fn slot_json(text: &str) -> Value {
    match lakehouse_bi::params::slot_param(text) {
        Some(name) => json!({ "param": name }),
        None => json!(text),
    }
}

fn push_shape_fields(def: &ChartInput, out: &mut Vec<(&'static str, Value)>) {
    const NAMES: [&str; 14] = [
        "filters",
        "sort",
        "other",
        "groupings",
        "steps",
        "joins",
        "bin",
        "breakdownBin",
        // `BI-46` review round 1, R8: a date breakdown grouped by a period is
        // part of the chart; without it the file describes one series per day.
        "breakdownGrain",
        "grid",
        "referenceLines",
        "layers",
        "draw",
        "axis",
    ];
    let Ok(Value::Object(fields)) = serde_json::to_value(&def.shape) else {
        return;
    };
    for name in NAMES {
        if let Some(value) = fields.get(name) {
            out.push((name, value.clone()));
        }
    }
}

/// The `BI-16` part B fields of a definition (goal, bands, histogram ranges,
/// the address and description of an image or web card), present only on the
/// charts that carry them.
fn push_type_fields(def: &ChartInput, out: &mut Vec<(&'static str, Value)>) {
    const NAMES: [&str; 8] = [
        "goal",
        "bands",
        "histogram",
        "url",
        "alt",
        "start",
        "end",
        "progress",
    ];
    let Ok(Value::Object(fields)) = serde_json::to_value(&def.types) else {
        return;
    };
    for name in NAMES {
        if let Some(value) = fields.get(name) {
            out.push((name, value.clone()));
        }
    }
}

/// The `BI-16` part A fields of a definition (raw table, pivot, comparison),
/// present only on the charts that carry them, so the exported shape of every
/// earlier chart does not change.
fn push_table_fields(def: &ChartInput, out: &mut Vec<(&'static str, Value)>) {
    const NAMES: [&str; 10] = [
        "tableMode",
        "columns",
        "rows",
        "values",
        "totals",
        "sortColumn",
        "sortDir",
        "columnSettings",
        "compare",
        "goodDirection",
    ];
    let Ok(Value::Object(fields)) = serde_json::to_value(&def.tables) else {
        return;
    };
    for name in NAMES {
        if let Some(value) = fields.get(name) {
            out.push((name, value.clone()));
        }
    }
}

// ── /api/dashboard/embed-info ───────────────────────────────────────────

/// Query parameters for `GET /api/dashboard/embed-info`.
#[derive(Debug, Deserialize)]
pub struct EmbedInfoQuery {
    #[serde(default)]
    board: Option<String>,
    /// `BI-26`: sign the sample for this chart instead of the dashboard.
    #[serde(default)]
    chart: Option<String>,
}

/// `GET /api/dashboard/embed-info` — this board's embed status and a
/// freshly-signed sample token.
///
/// # D2 (post-cutover): the signing secret is no longer returned
///
/// The `TypeScript` original (and this route, pre-fix) returned the raw
/// HMAC signing secret in the response body — `{"secret": "<64-hex>",
/// "enabled": bool, "sampleToken": "<jwt>"}`. That treated the console as
/// the only trusted surface, which stopped being true once this route sat
/// behind real authentication: any authenticated caller (not just an
/// admin) could read the key that signs EVERY embed JWT for EVERY
/// dashboard and forge tokens offline, bypassing `routes::embed::data`'s
/// verification entirely. A signing key must never cross the wire.
///
/// The fix keeps `enabled` and `sampleToken` — minting a sample token
/// server-side for an authenticated console user is the legitimate use
/// case the secret was being exposed for — and simply omits `secret`.
/// `rust/tests/parity/corpus/dashboard-embed-info.json` and
/// `rust/tests/parity/README.md` are updated accordingly; this is a
/// deliberate, documented parity divergence, not drift.
///
/// # Errors
///
/// 400 when `board` is missing/`"default"`; 404 when the board doesn't
/// exist; 500 on any other `ClickHouse` failure.
pub async fn embed_info(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Query(q): Query<EmbedInfoQuery>,
) -> Response {
    if let Err(err) =
        crate::routes::dashboard_access::require_can_ever(&state, &principal, Level::Manage).await
    {
        return crate::error::ApiRejection(err).into_response();
    }
    let id = q.board.unwrap_or_default();
    if id.is_empty() || id == "default" {
        return (
            StatusCode::BAD_REQUEST,
            ApiJson(json!({ "error": "invalid dashboard" })),
        )
            .into_response();
    }
    // BI-19 B2 (plan D8): this is the Share dialog's embed state and mints a
    // sample token, so it is for somebody who manages the dashboard (404 for one
    // they cannot see, 403 for one they only view or edit).
    let viewer = match crate::routes::dashboard_access::scope_for_write(&state, &principal).await {
        Ok(scope) => {
            if let Err(err) = crate::routes::dashboard_access::require_board_level(
                &state,
                &scope,
                &id,
                Level::Manage,
            )
            .await
            {
                return crate::error::ApiRejection(err).into_response();
            }
            scope.viewer
        }
        Err(err) => return crate::error::ApiRejection(err).into_response(),
    };
    match embed_info_body(
        &state,
        &id,
        q.chart.as_deref(),
        &viewer,
        &principal,
        &headers,
    )
    .await
    {
        Ok(Some(body)) => (StatusCode::OK, ApiJson(body)).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            ApiJson(json!({ "error": "not_found" })),
        )
            .into_response(),
        Err(err) => crate::error::ApiRejection(err).into_response(),
    }
}

fn embed_info_access(board: &store::Board, max_lifetime: u64) -> Value {
    // SEC-12: what the Share dialog shows beside the sample token. `null`
    // when nothing has been withdrawn, so the dialog does not print "1970".
    let revoked_before = if board.embed_access.revoked_before == 0 {
        Value::Null
    } else {
        json!(board.embed_access.revoked_before)
    };
    json!({
        "maxLifetimeSeconds": max_lifetime,
        "revokedBefore": revoked_before,
        "allowedOrigins": board.embed_access.origins,
        // BI-26 (D8): each filter column's embed mode and the columns that
        // can be given one (the board's saved filters), for the Share dialog.
        "filterModes": board.embed_access.filter_modes,
        // BI-26 review fix R3: filters that do not pick values (a range, a
        // relative date, a text match) can only be hidden in an embed.
        "hiddenOnlyColumns": board
            .filters
            .iter()
            .flatten()
            .filter(|f| !f.column.is_empty() && !f.op.is_in())
            .map(|f| f.column.clone())
            .collect::<std::collections::BTreeSet<_>>(),
        "filterColumns": board
            .filters
            .iter()
            .flatten()
            .filter(|f| !f.column.is_empty())
            .map(|f| f.column.clone())
            .collect::<std::collections::BTreeSet<_>>(),
    })
}

async fn embed_info_body(
    state: &AppState,
    id: &str,
    chart: Option<&str>,
    viewer: &Viewer,
    principal: &Principal,
    headers: &HeaderMap,
) -> Result<Option<Value>, ApiError> {
    let Some(board) = store::get_board(&state.clickhouse, id, viewer)
        .await
        .map_err(|err| {
            upstream_error::ch_error_as(
                &upstream_error::DATABASE,
                &err,
                upstream_error::FailedAs::Internal,
            )
        })?
    else {
        return Ok(None);
    };
    let enabled = board.embed_enabled.unwrap_or(false);
    // `ADM-8`: the longest life a token may have comes from the resolver,
    // so a console's saved limit is what the Share dialog shows.
    let max_lifetime = crate::runtime_settings::sign_in(state)
        .await
        .embed_max_lifetime_secs;
    let access = embed_info_access(&board, max_lifetime);
    let with_access = |mut body: Value| {
        if let (Some(map), Some(extra)) = (body.as_object_mut(), access.as_object()) {
            map.extend(extra.clone());
        }
        body
    };
    // SEC-12: no secret, no signed embedding. Said as `supported: false` with
    // the reason, and no sample token (nothing can sign one).
    let Some(secret) = state.config.embed_secret.as_deref() else {
        return Ok(Some(with_access(json!({
            "enabled": enabled,
            "supported": false,
            "reason": crate::routes::embed::EMBEDDING_NOT_CONFIGURED,
        }))));
    };
    // SEC-90 (LH-GOV-6-02): a sample token executes as `Dashboard Viewer`.
    // Never mint one for a manager whose own live view is narrower (table
    // restrictions, column masks, row filters, or tenant reach); report
    // `supported: false` with an honest reason and omit `sampleToken`.
    if let crate::dashboard_visibility::EmbedPublisherCoverage::Refused(reason) =
        crate::dashboard_visibility::publisher_covers_embed_viewer(state, principal, headers, id)
            .await?
    {
        return Ok(Some(with_access(json!({
            "enabled": enabled,
            "supported": false,
            "reason": reason,
        }))));
    }
    let iat = now_unix_seconds();
    // The sample lives an hour, or the configured maximum when that is lower:
    // a sample the API would refuse is no sample.
    #[allow(
        clippy::cast_precision_loss,
        reason = "a lifetime limit in seconds; far below 2^53"
    )]
    let lifetime = 3600.0_f64.min(max_lifetime as f64);
    // BI-26 (D8): a sample for one chart names it (and not the dashboard); the
    // locked filters' saved values ride as `params`, so the sample is not
    // refused for a locked value it forgot (feature decision 6).
    let named_chart = match chart {
        Some(c)
            if store::list_stored_charts(&state.clickhouse, viewer)
                .await
                .map_err(|err| {
                    upstream_error::ch_error_as(
                        &upstream_error::DATABASE,
                        &err,
                        upstream_error::FailedAs::Internal,
                    )
                })?
                .iter()
                .any(|s| s.spec.id == c && s.board == id) =>
        {
            Some(c.to_owned())
        }
        _ => None,
    };
    let claims = lakehouse_embed::EmbedClaims {
        resource: Some(lakehouse_embed::EmbedResource {
            dashboard: named_chart.is_none().then(|| id.to_owned()),
            chart: named_chart,
        }),
        params: Some(locked_sample_params(&board)),
        exp: Some(iat + lifetime),
        // SEC-12: a token must carry `iat` and `exp`; the sample also gets a
        // `jti` so the Share dialog can show a token that can be withdrawn.
        iat: Some(iat),
        jti: Some(uuid::Uuid::new_v4().simple().to_string()),
    };
    let sample_token = lakehouse_embed::sign_embed(&claims, secret);
    // D2: `secret` is deliberately NOT included in the response — see this
    // function's doc comment. Only `enabled` and a freshly-signed
    // `sampleToken` (the legitimate use case the secret used to serve) go
    // over the wire.
    Ok(Some(with_access(json!({
        "enabled": enabled,
        "supported": true,
        "sampleToken": sample_token,
    }))))
}

/// The `params` of a sample token: for each filter whose embed mode is locked,
/// its saved value (an `in` filter's values) under its column.
fn locked_sample_params(board: &lakehouse_bi::store::Board) -> HashMap<String, Value> {
    use lakehouse_bi::embed_access::FilterMode;
    board
        .filters
        .iter()
        .flatten()
        .filter(|f| {
            !f.column.is_empty()
                && board.embed_access.mode_of(&f.column) == FilterMode::Locked
                && !f.values.is_empty()
        })
        .map(|f| (f.column.clone(), json!(f.values)))
        .collect()
}

fn now_unix_seconds() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
        .floor()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    /// `BI-1` review fix (SHOULD-FIX) R4: only a raw table's rows lift a SQL
    /// source's tile cap; a grouped statement is sent exactly as the tile reads it.
    #[test]
    fn only_a_raw_table_lifts_the_sql_source_cap_in_its_download() {
        let tile = format!(
            "SELECT region, sum(n) AS n FROM (SELECT 1\n) AS src GROUP BY region{}",
            lakehouse_bi::builder::SQL_SOURCE_SETTINGS
        );
        assert_eq!(export_statement_settings(false, tile.clone(), None), tile);
        let rows = export_statement_settings(true, tile.clone(), None);
        assert_ne!(rows, tile);
        assert!(rows.contains("max_result_rows = 1000001"), "{rows}");
        assert!(!rows.contains("max_result_rows = 2000"), "{rows}");
    }

    /// `BI-5` review S4: a grouped file runs under the caller's limits, as the
    /// tile does, so an administrator's change reaches the file too.
    #[test]
    fn a_grouped_download_takes_the_callers_limits_like_its_tile() {
        let tile = format!(
            "SELECT region, sum(n) AS n FROM (SELECT 1\n) AS src GROUP BY region{}",
            lakehouse_bi::builder::SQL_SOURCE_SETTINGS
        );
        let mut limits = crate::query_limits::Snapshot::default().effective_for_roles(&[]);
        limits.chart_rows = 500;
        limits.timeout = std::time::Duration::from_secs(120);
        let got = export_statement_settings(false, tile, Some(&limits));
        assert!(
            got.contains("max_result_rows = 501") && got.contains("max_execution_time = 120"),
            "{got}"
        );
    }

    #[test]
    fn strip_non_ident_removes_everything_but_word_chars() {
        assert_eq!(strip_non_ident("mart_wisman"), "mart_wisman");
        assert_eq!(strip_non_ident("a b'; DROP--"), "abDROP");
    }

    #[test]
    fn is_numeric_type_matches_int_float_decimal() {
        assert!(is_numeric_type("UInt16"));
        assert!(is_numeric_type("Float64"));
        assert!(is_numeric_type("Decimal(10,2)"));
        assert!(!is_numeric_type("String"));
    }

    #[test]
    fn is_strict_ident_requires_leading_letter_or_underscore() {
        assert!(is_strict_ident("mart_wisman"));
        assert!(is_strict_ident("_hidden"));
        assert!(!is_strict_ident("2024col"));
        assert!(!is_strict_ident("not!valid"));
        assert!(!is_strict_ident(""));
    }

    #[test]
    fn esc_doubles_backslashes_and_quotes() {
        assert_eq!(esc("O'Brien\\x"), "O''Brien\\\\x");
    }

    #[test]
    fn yaml_value_quotes_non_plain_strings() {
        assert_eq!(yaml_value(&json!("mart_wisman")), "mart_wisman");
        assert_eq!(
            yaml_value(&json!("Sample — Visitors")),
            "\"Sample — Visitors\""
        );
        assert_eq!(yaml_value(&json!(null)), "~");
        assert_eq!(yaml_value(&json!(3_000_000)), "3000000");
    }

    #[test]
    fn board_edit_allows_only_a_layout_on_the_default_board() {
        let body = |json: &str| serde_json::from_str::<BoardEditBody>(json).unwrap();
        assert!(board_edit_allowed(&body(r#"{"id":"default","layout":{}}"#)));
        assert!(!board_edit_allowed(&body(r#"{"id":"default","name":"x"}"#)));
        assert!(!board_edit_allowed(&body(
            r#"{"id":"default","public":true}"#
        )));
        assert!(!board_edit_allowed(&body(
            r#"{"id":"default","layout":{},"embed":true}"#
        )));
        assert!(board_edit_allowed(&body(
            r#"{"id":"b_1","name":"x","public":true}"#
        )));
        assert!(!board_edit_allowed(&body(r#"{"layout":{}}"#)));
        // The built-in board lives outside the folder tree.
        assert!(!board_edit_allowed(&body(
            r#"{"id":"default","folderId":"f_1"}"#
        )));
        assert!(board_edit_allowed(&body(
            r#"{"id":"b_1","folderId":"f_1"}"#
        )));
    }

    #[test]
    fn the_saved_refresh_is_a_listed_interval_or_a_400_of_ours() {
        for ok in [0_u32, 60, 300, 600, 900, 1800, 3600] {
            assert_eq!(checked_refresh(Some(i64::from(ok))).unwrap(), Some(ok));
        }
        assert_eq!(checked_refresh(None).unwrap(), None);
        for bad in [-1, 1, 59, 3601, i64::MAX, i64::MIN] {
            let err = checked_refresh(Some(bad)).unwrap_err();
            assert!(
                matches!(err, ApiError::BadRequest(ref m) if m.starts_with("refreshSeconds must be one of 0, 60, 300")),
                "{bad}: {err:?}"
            );
        }
    }

    #[test]
    fn the_built_in_board_may_save_a_refresh_as_it_may_save_a_layout() {
        let body: BoardEditBody =
            serde_json::from_str(r#"{"id":"default","refreshSeconds":300}"#).unwrap();
        assert!(board_edit_allowed(&body));
        assert_eq!(body.refresh_seconds, Some(300));
    }

    /// `BI-34`: a third concurrent download is refused with a 429 and a fixed
    /// sentence, and a slot freed by a finished one is taken again.
    #[test]
    fn a_third_concurrent_download_is_refused_with_a_429() {
        let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(crate::state::EXPORT_AT_ONCE));
        let held: Vec<_> = (0..crate::state::EXPORT_AT_ONCE)
            .map(|_| take_export_slot(&slots).unwrap())
            .collect();
        let refused = take_export_slot(&slots).unwrap_err();
        assert_eq!(refused.status(), 429);
        assert_eq!(refused.to_string(), crate::export::EXPORT_BUSY);
        drop(held);
        assert!(take_export_slot(&slots).is_ok());
    }

    /// `BI-27`: the file name and the headers of a download the byte cap cut
    /// name the rows the file holds, not the row cap it never reached.
    #[tokio::test]
    async fn a_download_cut_by_bytes_names_the_rows_it_holds() {
        use crate::export::{
            ExportOptions, FileFormat, RowSource, Values, write_export_with_byte_cap,
        };

        struct Rows(usize);
        impl RowSource for Rows {
            fn names(&self) -> &[String] {
                static NAMES: std::sync::LazyLock<Vec<String>> =
                    std::sync::LazyLock::new(|| vec!["n".to_owned()]);
                &NAMES
            }
            fn types(&self) -> &[String] {
                static TYPES: std::sync::LazyLock<Vec<String>> =
                    std::sync::LazyLock::new(|| vec!["String".to_owned()]);
                &TYPES
            }
            fn next_row(
                &mut self,
            ) -> impl std::future::Future<
                Output = Result<Option<Vec<Value>>, lakehouse_clickhouse::ChError>,
            > + Send {
                let row = (self.0 > 0).then(|| {
                    self.0 -= 1;
                    vec![json!("xxxx")]
                });
                std::future::ready(Ok(row))
            }
        }
        let (labels, formats) = (HashMap::new(), HashMap::new());
        let options = ExportOptions {
            format: FileFormat::Csv,
            values: Values::Raw,
            cap: 100,
            locale: "en-US",
            labels: &labels,
            formats: &formats,
            note: None,
        };
        // The byte-order mark and "n\r\n" are 6 bytes, a row 6: room for two.
        let written = write_export_with_byte_cap(&mut Rows(10), &options, Some(18))
            .await
            .unwrap();
        assert_eq!((written.rows, written.cut), (2, true));
        assert_eq!(cut_rows(&written, 100), 2);
        assert_eq!(written.cut_by(100), Some("bytes"));
        assert_eq!(
            export_file_name(
                "Visits",
                "csv",
                (written.cut.then_some(cut_rows(&written, 100)), false)
            ),
            "Visits-first-2-rows.csv"
        );
        let response = export_response(
            written,
            "Visits-first-2-rows.csv",
            FileFormat::Csv,
            (2, Some("bytes")),
        );
        let headers = response.headers();
        assert_eq!(headers["x-export-cut"], "true");
        assert_eq!(headers["x-export-cap"], "2");
        assert_eq!(headers["x-export-cut-by"], "bytes");
    }

    /// BI-28: a file made while a dashboard filter did not apply says so in its
    /// name, after the cut, and a file with no skipped filter is named as before.
    #[test]
    fn a_file_name_says_when_a_filter_was_not_applied() {
        assert_eq!(
            export_file_name("Visits", "csv", (None, false)),
            "Visits.csv"
        );
        assert_eq!(
            export_file_name("Visits", "xlsx", (None, true)),
            "Visits-filters-not-applied.xlsx"
        );
        assert_eq!(
            export_file_name("Visits", "csv", (Some(50), true)),
            "Visits-first-50-rows-filters-not-applied.csv"
        );
    }

    /// BI-6: the export lists a chart's own filters, sort, "Other", groupings
    /// and the measures that carry an aggregate of their own, and a chart that
    /// has none of them is exported exactly as before.
    #[test]
    fn the_yaml_export_lists_the_chart_builder_fields_and_only_when_present() {
        let def = |extra: Value| -> ChartInput {
            let mut base = json!({
                "title": "t", "kind": "bar", "mart": "mart_x", "dimension": "kab",
                "measures": ["visitors"], "limit": 5, "order": "desc",
            });
            base.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            serde_json::from_value(base).unwrap()
        };
        let keys = |d: &ChartInput| -> Vec<&'static str> {
            chart_def_fields(d).iter().map(|(k, _)| *k).collect()
        };
        let plain = def(json!({}));
        for key in ["filters", "sort", "other", "groupings"] {
            assert!(
                !keys(&plain).contains(&key),
                "{key} leaked into an older chart"
            );
        }
        let shaped = def(json!({
            "measures": ["visitors", {"column": "stay", "aggregate": "avg"}],
            "filters": [{"column": "category", "values": ["Office"]}],
            "sort": {"by": "visitors", "dir": "desc"}, "other": true,
        }));
        let fields: std::collections::HashMap<_, _> =
            chart_def_fields(&shaped).into_iter().collect();
        assert_eq!(
            fields["measures"],
            json!(["visitors", {"column": "stay", "aggregate": "avg"}])
        );
        assert_eq!(fields["filters"][0]["column"], "category");
        assert_eq!(fields["sort"], json!({"by": "visitors", "dir": "desc"}));
        assert_eq!(fields["other"], json!(true));
        let stepped = def(json!({
            "steps": [{"filter": [{"column": "visitors", "op": "gt", "value": "1000"}]}],
        }));
        let fields: std::collections::HashMap<_, _> =
            chart_def_fields(&stepped).into_iter().collect();
        assert_eq!(fields["steps"][0]["filter"][0]["op"], "gt");
        // BI-7: the joins are exported as written, and only when present.
        assert!(!keys(&plain).contains(&"joins"));
        let joined = def(json!({
            "joins": [{
                "mart": "mart_y", "type": "left",
                "on": [{"left": "kab", "op": "=", "right": "kab"}],
            }],
        }));
        let fields: std::collections::HashMap<_, _> =
            chart_def_fields(&joined).into_iter().collect();
        assert_eq!(fields["joins"][0]["type"], "left");
        assert_eq!(fields["joins"][0]["on"][0]["op"], "=");
        // BI-10: bins and grids are exported as written, and only when present.
        assert!(!keys(&plain).contains(&"bin") && !keys(&plain).contains(&"grid"));
        let binned = def(json!({
            "dimension": "visitors", "bin": {"mode": "width", "width": 500},
            "breakdown": "stay", "breakdownBin": {"mode": "count", "count": 10},
        }));
        let fields: std::collections::HashMap<_, _> =
            chart_def_fields(&binned).into_iter().collect();
        assert_eq!(fields["bin"], json!({"mode": "width", "width": 500}));
        assert_eq!(fields["breakdownBin"]["count"], 10);
        // `BI-46` review round 1, R8: a date breakdown's grain is part of the
        // chart; an export without it describes one series per day.
        assert!(!keys(&plain).contains(&"breakdownGrain"));
        let grained = def(json!({
            "dimension": "kab", "breakdown": "d", "breakdownGrain": "month",
        }));
        let fields: std::collections::HashMap<_, _> =
            chart_def_fields(&grained).into_iter().collect();
        assert_eq!(fields["breakdownGrain"], json!("month"));
        let mapped = def(json!({
            "kind": "pointmap", "lat": "a", "lon": "b", "grid": {"size": "auto"},
        }));
        let fields: std::collections::HashMap<_, _> =
            chart_def_fields(&mapped).into_iter().collect();
        assert_eq!(fields["grid"], json!({"size": "auto"}));
        let table = def(json!({
            "kind": "table", "dimension": "",
            "groupings": [{"column": "kab"}, {"column": "d", "grain": "month"}],
        }));
        let grouped: std::collections::HashMap<_, _> =
            chart_def_fields(&table).into_iter().collect();
        assert_eq!(grouped["groupings"][1]["grain"], "month");
    }

    /// BI-13: the export lists `layers`, `draw` and `axis` as written and only
    /// when present, so a chart saved before keeps its exported shape.
    #[test]
    fn the_yaml_export_lists_layers_draw_and_axis_only_when_present() {
        let def = |extra: Value| -> ChartInput {
            let mut base = json!({
                "title": "t", "kind": "bar", "mart": "mart_x", "dimension": "month",
                "measures": ["visitors"], "limit": 5, "order": "none",
            });
            base.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            serde_json::from_value(base).unwrap()
        };
        let keys = |d: &ChartInput| -> Vec<&'static str> {
            chart_def_fields(d).iter().map(|(k, _)| *k).collect()
        };
        let plain = def(json!({}));
        for key in ["layers", "draw", "axis"] {
            assert!(
                !keys(&plain).contains(&key),
                "{key} leaked into an older chart"
            );
        }
        let combined = def(json!({
            "draw": "bar", "axis": "left",
            "layers": [{
                "mart": "mart_y", "dimension": "month", "measures": ["rooms"],
                "draw": "line", "axis": "right", "label": "Rooms",
            }],
        }));
        let fields: std::collections::HashMap<_, _> =
            chart_def_fields(&combined).into_iter().collect();
        assert_eq!(fields["draw"], "bar");
        assert_eq!(fields["axis"], "left");
        assert_eq!(fields["layers"][0]["mart"], "mart_y");
        assert_eq!(fields["layers"][0]["axis"], "right");
        assert_eq!(fields["layers"][0]["label"], "Rooms");
    }

    /// BI-2: the YAML export lists a measure that is a metric and a filter that
    /// is a segment by name, in the form they are written with, and nothing
    /// is added to a chart that uses neither.
    #[test]
    fn the_yaml_export_lists_metrics_and_segments_by_name() {
        let def: ChartInput = serde_json::from_value(json!({
            "title": "t", "kind": "bar", "mart": "mart_x", "dimension": "month",
            "measures": [{ "metric": "total_visitors" }, "rooms"],
            "filters": [{ "segment": "domestic" }, { "column": "category", "values": ["a"] }],
        }))
        .unwrap();
        let fields: std::collections::HashMap<_, _> = chart_def_fields(&def).into_iter().collect();
        assert_eq!(
            fields["measures"],
            json!([{ "metric": "total_visitors" }, "rooms"])
        );
        assert_eq!(fields["filters"][0]["segment"], "domestic");
        assert!(fields["filters"][0].get("column").is_none());
        assert_eq!(fields["filters"][1]["column"], "category");
    }

    /// BI-13: a records list for one of a chart's other questions reads that
    /// question's own source, filters and joins; a bad index is refused.
    #[test]
    fn a_records_list_names_a_question_by_its_index_and_refuses_a_bad_one() {
        let chart: StoredChartSpec = {
            let def: ChartInput = serde_json::from_value(json!({
                "title": "t", "kind": "bar", "mart": "mart_x", "dimension": "month",
                "measures": ["visitors"],
                "layers": [
                    { "mart": "mart_y", "dimension": "month", "measures": ["rooms"],
                      "draw": "line", "axis": "right",
                      "filters": [{ "column": "kind", "values": ["hotel"] }] },
                    { "sqlSource": "s_1", "dimension": "month", "measures": ["w"],
                      "draw": "bar", "axis": "left" },
                ],
            }))
            .unwrap();
            let spec: lakehouse_bi::store::ChartSpec = serde_json::from_value(json!({
                "id": "c_1", "title": "t", "kind": "bar", "mart": "mart_x", "sql": "SELECT 1",
                "x": "month", "y": "visitors",
            }))
            .unwrap();
            StoredChartSpec {
                spec,
                source: ChartSource::Ui,
                board: "default".to_owned(),
                def,
                has_year: false,
                created_by: None,
                created_at: None,
            }
        };
        assert!(layer_of(&chart, None).unwrap().is_none());
        assert!(layer_of(&chart, Some(" ")).unwrap().is_none());
        let first = layer_of(&chart, Some("0")).unwrap().unwrap();
        assert_eq!(first.mart, "mart_y");
        assert_eq!(first.filters.as_ref().unwrap().len(), 1);
        let second = layer_of(&chart, Some("1")).unwrap().unwrap();
        assert_eq!(second.sql_source.as_deref(), Some("s_1"));
        assert!(matches!(
            layer_of(&chart, Some("2")),
            Err(ApiError::NotFound(_))
        ));
        assert!(matches!(
            layer_of(&chart, Some("-1")),
            Err(ApiError::BadRequest(_))
        ));
        assert!(matches!(
            layer_of(&chart, Some("first")),
            Err(ApiError::BadRequest(_))
        ));
    }

    #[test]
    fn yaml_board_omits_layout_when_absent() {
        let out = yaml_board("default", "Main", None, None);
        assert_eq!(out, "  - id: default\n    name: Main\n");
    }

    #[test]
    fn yaml_board_renders_nonempty_layout() {
        let mut layout = LayoutMap::new();
        layout.insert(
            "c1".to_owned(),
            store::TileBox {
                x: 0,
                y: 0,
                w: 3,
                h: 5,
                tab: None,
            },
        );
        layout.insert(
            "c2".to_owned(),
            store::TileBox {
                x: 3,
                y: 0,
                w: 3,
                h: 5,
                tab: Some("t_maps".to_owned()),
            },
        );
        let out = yaml_board("b1", "Board 1", Some(&layout), None);
        assert!(out.contains("    layout:\n"));
        assert!(out.contains("      c1: { x: 0, y: 0, w: 3, h: 5 }"));
        // BI-18 part C: the tab only on a tile that names one.
        assert!(out.contains("      c2: { x: 3, y: 0, w: 3, h: 5, tab: t_maps }"));
    }

    // ── DATA-12 part 3: marks on the mart list ───────────────────────────
    mod marks {
        use std::collections::HashMap;

        // Force-links `lakehouse-test-support` so its `#[ctor]` Postgres
        // testcontainer bootstrap runs for this test binary.
        use lakehouse_test_support as _;

        use super::super::*;
        use crate::config::Config;

        fn state_for(pool: &lakehouse_store::PgPool) -> AppState {
            let options = pool.connect_options();
            let mut env = HashMap::new();
            env.insert(
                "DATABASE_URL".to_owned(),
                format!(
                    "postgres://{}:postgres@{}:{}/{}",
                    options.get_username(),
                    options.get_host(),
                    options.get_port(),
                    options.get_database().expect("a named database"),
                ),
            );
            AppState::new(Config::from_map(&env).expect("a valid test Config"))
        }

        async fn deprecate(pool: &lakehouse_store::PgPool, id: &str, replacement: Option<&str>) {
            lakehouse_store::annotation::set_certification(
                pool,
                &lakehouse_store::annotation::CertificationInput {
                    asset_id: id.to_owned(),
                    status: "deprecated".to_owned(),
                    note: Some("Use the v2 mart".to_owned()),
                    replacement_asset_id: replacement.map(str::to_owned),
                    certified_by: "Rina".to_owned(),
                },
            )
            .await
            .unwrap();
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn a_deprecated_mart_reaches_the_picker_payload_with_its_note_and_replacement(
            pool: lakehouse_store::PgPool,
        ) {
            deprecate(&pool, "serving.orders", Some("serving.orders_v2")).await;
            let mut body = json!({ "marts": [
                { "name": "orders", "rows": 10 },
                { "name": "orders_v2", "rows": 12 },
                { "name": "stock", "rows": 3 },
            ]});

            mark_marts(&state_for(&pool), &mut body).await;

            let orders = &body["marts"][0];
            assert_eq!(orders["certification"], json!("deprecated"));
            assert_eq!(orders["certificationNote"], json!("Use the v2 mart"));
            assert_eq!(orders["replacementAssetId"], json!("serving.orders_v2"));
            assert_eq!(orders["replacementName"], json!("orders_v2"));
            assert_eq!(orders["rows"], json!(10), "the existing fields are kept");
            assert!(body["marts"][1].get("certification").is_none());
            assert!(body["marts"][2].get("certification").is_none());
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn a_list_with_no_marks_is_left_exactly_as_it_was(pool: lakehouse_store::PgPool) {
            let original = json!({ "marts": [{ "name": "orders", "rows": 10 }] });
            let mut body = original.clone();
            mark_marts(&state_for(&pool), &mut body).await;
            assert_eq!(body, original);
        }
    }
}

#[cfg(test)]
mod records_enforcement {
    //! Drill-down review fix: `/api/dashboard/records` must go through the
    //! same `policy_engine::rewrite_sql_for_roles` path as the tiles. Same
    //! two-harness shape as `support::run_spec_sql_enforcement`: a real
    //! (ephemeral) Postgres with a real policy row, and a wiremock
    //! `ClickHouse`.

    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use lakehouse_clickhouse::ChClient;
    use lakehouse_core::ApiError;
    use lakehouse_store::PgPool;
    use lakehouse_store::governance::{self, CreatePolicyInput};
    use wiremock::matchers::{body_string_contains, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::{RecordsQuery, records_for_roles};
    use crate::policy_engine::PolicyEngineObligations;
    use crate::sql_rewrite::PlaceholderValues;

    fn drill(mart: &str, column: &str, value: &str) -> RecordsQuery {
        RecordsQuery {
            mart: Some(mart.to_owned()),
            column: Some(column.to_owned()),
            value: Some(value.to_owned()),
            ..RecordsQuery::default()
        }
    }

    /// Answers both `system.columns` lookups the drill-down makes: the
    /// route's own column check (reads `name`/`type`) and the policy engine's
    /// column resolution (reads `name`/`default_*`), and the total (`count()`).
    async fn mount_mart_columns(server: &MockServer) {
        Mock::given(method("POST"))
            .and(body_string_contains("count() AS n"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "meta": [{"name": "n", "type": "UInt64"}],
                "data": [{"n": "1"}],
                "rows": 1,
            })))
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(body_string_contains("system.columns"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "meta": [
                    {"name": "name", "type": "String"},
                    {"name": "type", "type": "String"},
                    {"name": "default_kind", "type": "String"},
                    {"name": "default_expression", "type": "String"},
                ],
                "data": [
                    {"name": "id", "type": "UInt64", "default_kind": "", "default_expression": ""},
                    {"name": "email", "type": "String", "default_kind": "", "default_expression": ""},
                    {"name": "region", "type": "String", "default_kind": "", "default_expression": ""},
                ],
                "rows": 3,
            })))
            .mount(server)
            .await;
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn drill_down_rows_are_masked_like_the_tile_they_came_from(
        pool: PgPool,
    ) -> sqlx::Result<()> {
        governance::create_policy(
            &pool,
            &CreatePolicyInput {
                name: "drill-down-masking-test".to_owned(),
                kind: "Row filter".to_owned(),
                subjects: "Analyst".to_owned(),
                resources: "serving.mart_x".to_owned(),
                effect: "Permit with obligation".to_owned(),
                conditions: Some(
                    r#"{"roles":["Analyst"],"table":"serving.mart_x","mask":["email"]}"#.to_owned(),
                ),
                activate: true,
                owner: None,
            },
        )
        .await
        .expect("seeding the governing policy must succeed");

        let server = MockServer::start().await;
        mount_mart_columns(&server).await;
        Mock::given(method("POST"))
            .and(body_string_contains("replaceRegexpOne"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "meta": [
                    {"name": "id", "type": "UInt64"},
                    {"name": "email", "type": "String"},
                    {"name": "region", "type": "String"},
                ],
                "data": [{"id": "1", "email": "***", "region": "north"}],
                "rows": 1,
            })))
            .mount(&server)
            .await;
        let ch = ChClient::new(server.uri(), "default".to_owned(), String::new());
        let obligations = PolicyEngineObligations::new(Some(&pool), &ch);
        let state = crate::state::AppState::without_a_database();

        let body = records_for_roles(
            &ch,
            drill("mart_x", "region", "north"),
            (
                &["Analyst".to_owned()],
                &lakehouse_bi::access::Viewer::system(),
            ),
            &PlaceholderValues::none(),
            &obligations,
            &lakehouse_bi::grain::TimeContext::default(),
            &crate::routes::query::StatementGate::unrestricted(&state),
        )
        .await
        .expect("a masked drill-down still answers");

        assert_eq!(body["rows"][0]["email"], "***");
        let requests = server
            .received_requests()
            .await
            .expect("mock server records requests");
        let row_queries: Vec<String> = requests
            .iter()
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .filter(|b| b.contains("north"))
            .collect();
        assert!(
            !row_queries.is_empty(),
            "the row query must reach ClickHouse"
        );
        assert!(
            row_queries
                .iter()
                .all(|b| b.contains("replaceRegexpOne(toString(`email`)")),
            "every drill-down row query must be the masked rewrite, never the raw SELECT *: {row_queries:?}"
        );
        // BI-18·B: the page order survives the rewrite, and the total is
        // masked and row-filtered through the same path.
        assert!(
            row_queries
                .iter()
                .any(|b| b.contains("count() AS n") && b.contains("replaceRegexpOne")),
            "{row_queries:?}"
        );
        assert!(
            row_queries
                .iter()
                .filter(|b| !b.contains("count() AS n"))
                .all(|b| b.contains("ORDER BY ALL")),
            "{row_queries:?}"
        );
        Ok(())
    }

    /// BI-16 part A, plan section 4: a raw table that lists a masked column,
    /// or sorts by it, still gets the mask. The page and the total go through
    /// the same rewrite as a drill-down.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_raw_table_page_masks_a_listed_and_a_sorted_column(pool: PgPool) -> sqlx::Result<()> {
        governance::create_policy(
            &pool,
            &CreatePolicyInput {
                name: "raw-table-masking-test".to_owned(),
                kind: "Row filter".to_owned(),
                subjects: "Analyst".to_owned(),
                resources: "serving.mart_x".to_owned(),
                effect: "Permit with obligation".to_owned(),
                conditions: Some(
                    r#"{"roles":["Analyst"],"table":"serving.mart_x","mask":["email"]}"#.to_owned(),
                ),
                activate: true,
                owner: None,
            },
        )
        .await
        .expect("seeding the governing policy must succeed");

        let server = MockServer::start().await;
        mount_mart_columns(&server).await;
        Mock::given(method("POST"))
            .and(body_string_contains("replaceRegexpOne"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "meta": [{"name": "id", "type": "UInt64"}, {"name": "email", "type": "String"}],
                "data": [{"id": "1", "email": "***"}],
                "rows": 1,
            })))
            .mount(&server)
            .await;
        let ch = ChClient::new(server.uri(), "default".to_owned(), String::new());
        let obligations = PolicyEngineObligations::new(Some(&pool), &ch);
        let state = crate::state::AppState::without_a_database();
        let q = RecordsQuery {
            mart: Some("mart_x".to_owned()),
            columns: Some("id,email".to_owned()),
            sort_column: Some("email".to_owned()),
            sort_dir: Some("desc".to_owned()),
            ..RecordsQuery::default()
        };

        let body = records_for_roles(
            &ch,
            q,
            (
                &["Analyst".to_owned()],
                &lakehouse_bi::access::Viewer::system(),
            ),
            &PlaceholderValues::none(),
            &obligations,
            &lakehouse_bi::grain::TimeContext::default(),
            &crate::routes::query::StatementGate::unrestricted(&state),
        )
        .await
        .expect("a masked raw-table page still answers");

        assert_eq!(body["rows"][0]["email"], "***");
        let requests = server.received_requests().await.expect("requests recorded");
        let bodies: Vec<String> = requests
            .iter()
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .filter(|b| b.contains("serving.mart_x") && !b.contains("system."))
            .collect();
        assert!(!bodies.is_empty(), "the page must reach ClickHouse");
        assert!(
            bodies
                .iter()
                .all(|b| b.contains("replaceRegexpOne(toString(`email`)")),
            "every statement must carry the mask, listed or sorted: {bodies:?}"
        );
        Ok(())
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn drill_down_clickhouse_error_text_never_reaches_the_response(
        pool: PgPool,
    ) -> sqlx::Result<()> {
        let server = MockServer::start().await;
        mount_mart_columns(&server).await;
        Mock::given(method("POST"))
            .and(body_string_contains("north"))
            .respond_with(
                ResponseTemplate::new(500)
                    .set_body_string("Code: 60. DB::Exception: upstream-secret-detail"),
            )
            .mount(&server)
            .await;
        let ch = ChClient::new(server.uri(), "default".to_owned(), String::new());
        let obligations = PolicyEngineObligations::new(Some(&pool), &ch);

        let state = crate::state::AppState::without_a_database();
        let err = records_for_roles(
            &ch,
            drill("mart_x", "region", "north"),
            (&[], &lakehouse_bi::access::Viewer::system()),
            &PlaceholderValues::none(),
            &obligations,
            &lakehouse_bi::grain::TimeContext::default(),
            &crate::routes::query::StatementGate::unrestricted(&state),
        )
        .await
        .expect_err("a failing row query is an error");

        let text = format!("{err:?}");
        assert!(
            !text.contains("upstream-secret-detail"),
            "ClickHouse's own text leaked: {text}"
        );
        assert!(
            // SEC-11: the fixed message now carries a reference id after it.
            matches!(err, ApiError::Unprocessable(ref m) if m.starts_with("The dashboard query failed. Reference: ")),
            "expected the fixed 422, got {err:?}"
        );
        Ok(())
    }
}

#[cfg(test)]
mod values_enforcement {
    //! `/api/dashboard/values` reads data, so it is governed like the tiles
    //! (plan §8 item 3). Same two-harness shape as `records_enforcement`.

    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use lakehouse_clickhouse::ChClient;
    use lakehouse_store::PgPool;
    use lakehouse_store::governance::{self, CreatePolicyInput};
    use wiremock::matchers::{body_string_contains, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::{ValuesQuery, values_for_roles};
    use crate::policy_engine::PolicyEngineObligations;
    use crate::sql_rewrite::PlaceholderValues;

    #[sqlx::test(migrations = "../../migrations")]
    async fn filter_values_of_a_masked_column_are_masked(pool: PgPool) -> sqlx::Result<()> {
        governance::create_policy(
            &pool,
            &CreatePolicyInput {
                name: "values-masking-test".to_owned(),
                kind: "Row filter".to_owned(),
                subjects: "Analyst".to_owned(),
                resources: "serving.mart_x".to_owned(),
                effect: "Permit with obligation".to_owned(),
                conditions: Some(
                    r#"{"roles":["Analyst"],"table":"serving.mart_x","mask":["email"]}"#.to_owned(),
                ),
                activate: true,
                owner: None,
            },
        )
        .await
        .expect("seeding the governing policy must succeed");
        let server = MockServer::start().await;
        // Which marts have the column.
        Mock::given(method("POST"))
            .and(body_string_contains("SELECT table FROM system.columns"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "meta": [{"name": "table", "type": "String"}],
                "data": [{"table": "mart_x"}],
                "rows": 1,
            })))
            .mount(&server)
            .await;
        // The policy engine's column resolution.
        Mock::given(method("POST"))
            .and(body_string_contains("default_kind"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "meta": [
                    {"name": "name", "type": "String"},
                    {"name": "default_kind", "type": "String"},
                    {"name": "default_expression", "type": "String"},
                ],
                "data": [
                    {"name": "email", "default_kind": "", "default_expression": ""},
                    {"name": "region", "default_kind": "", "default_expression": ""},
                ],
                "rows": 2,
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_string_contains("replaceRegexpOne"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "meta": [{"name": "v", "type": "String"}],
                "data": [{"v": "***"}],
                "rows": 1,
            })))
            .mount(&server)
            .await;
        let ch = ChClient::new(server.uri(), "default".to_owned(), String::new());
        let obligations = PolicyEngineObligations::new(Some(&pool), &ch);

        let state = crate::state::AppState::without_a_database();
        let body = values_for_roles(
            &ch,
            ValuesQuery {
                column: Some("email".to_owned()),
                ..ValuesQuery::default()
            },
            &[],
            (
                &["Analyst".to_owned()],
                &lakehouse_bi::access::Viewer::system(),
            ),
            &PlaceholderValues::none(),
            &obligations,
            &lakehouse_bi::grain::TimeContext::default(),
            &crate::routes::query::StatementGate::unrestricted(&state),
        )
        .await
        .expect("masked values still answer");

        assert_eq!(body["values"], serde_json::json!(["***"]));
        let distinct_queries: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .filter(|b| b.contains("DISTINCT"))
            .collect();
        assert_ne!(distinct_queries, [] as [std::string::String; 0]);
        assert!(
            distinct_queries
                .iter()
                .all(|b| b.contains("replaceRegexpOne(toString(`email`)")),
            "every DISTINCT read must be the masked rewrite: {distinct_queries:?}"
        );
        Ok(())
    }

    /// QA `LH-BI-6-01` (`BI-47`, plan D8): a filter's value list reads the
    /// chart's own mart and no other, even when another mart holds a column of
    /// the same name. Before this, `mart` was ignored and the list was read
    /// over every mart that has the column.
    #[tokio::test]
    async fn the_values_of_a_charts_own_mart_are_read_from_that_mart_and_no_other() {
        let server = MockServer::start().await;
        // Two marts hold `province`; only `mart_a` is named.
        Mock::given(method("POST"))
            .and(body_string_contains(
                "SELECT table, name, type FROM system.columns",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "meta": [
                    {"name": "table", "type": "String"},
                    {"name": "name", "type": "String"},
                    {"name": "type", "type": "String"},
                ],
                "data": [
                    {"table": "mart_a", "name": "province", "type": "String"},
                    {"table": "mart_a", "name": "visitors", "type": "UInt64"},
                    {"table": "mart_b", "name": "province", "type": "String"},
                ],
                "rows": 3,
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_string_contains("DISTINCT"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "meta": [{"name": "v", "type": "String"}],
                "data": [{"v": "Bali"}],
                "rows": 1,
            })))
            .mount(&server)
            .await;
        let ch = ChClient::new(server.uri(), "default".to_owned(), String::new());
        let obligations = PolicyEngineObligations::new(None, &ch);
        let state = crate::state::AppState::without_a_database();

        let body = values_for_roles(
            &ch,
            ValuesQuery {
                column: Some("province".to_owned()),
                mart: Some("mart_a".to_owned()),
                ..ValuesQuery::default()
            },
            &[],
            (&[], &lakehouse_bi::access::Viewer::system()),
            &PlaceholderValues::none(),
            &obligations,
            &lakehouse_bi::grain::TimeContext::default(),
            &crate::routes::query::StatementGate::unrestricted(&state),
        )
        .await
        .expect("a named mart answers its values");

        assert_eq!(body["values"], serde_json::json!(["Bali"]));
        let reads: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .filter(|b| b.contains("DISTINCT"))
            .collect();
        assert_eq!(reads.len(), 1, "{reads:?}");
        assert!(reads[0].contains("serving.mart_a"), "{}", reads[0]);
        assert!(!reads[0].contains("mart_b"), "{}", reads[0]);
    }

    /// QA `LH-BI-6-01` (`BI-47`, plan D8): with a SQL source the list wraps
    /// that source's statement and reads no other table.
    #[tokio::test]
    async fn the_values_of_a_charts_sql_source_are_read_from_that_source() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_string_contains("FROM console.bi_source FINAL"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "meta": [{"name": "id", "type": "String"}],
                "data": [{
                    "id": "s_1",
                    "title": "src",
                    "sql": "SELECT province, channel FROM serving.mart_a",
                    "columns_json": serde_json::json!([
                        {"name": "province", "type": "String"},
                        {"name": "channel", "type": "String"},
                    ]).to_string(),
                    "folder_id": "",
                    "created_by": "u",
                    "updated_at": "2026-01-01 00:00:00",
                }],
                "rows": 1,
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_string_contains("DISTINCT"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "meta": [{"name": "v", "type": "String"}],
                "data": [{"v": "Bali"}],
                "rows": 1,
            })))
            .mount(&server)
            .await;
        // The store's bootstrap DDL: nothing this test reads.
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string("Ok."))
            .mount(&server)
            .await;
        let ch = ChClient::new(server.uri(), "default".to_owned(), String::new());
        let obligations = PolicyEngineObligations::new(None, &ch);
        let state = crate::state::AppState::without_a_database();

        let body = values_for_roles(
            &ch,
            ValuesQuery {
                column: Some("province".to_owned()),
                source: Some("s_1".to_owned()),
                ..ValuesQuery::default()
            },
            &[],
            (&[], &lakehouse_bi::access::Viewer::system()),
            &PlaceholderValues::none(),
            &obligations,
            &lakehouse_bi::grain::TimeContext::default(),
            &crate::routes::query::StatementGate::unrestricted(&state),
        )
        .await
        .expect("a named source answers its values");

        assert_eq!(body["values"], serde_json::json!(["Bali"]));
        let reads: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .filter(|b| b.contains("DISTINCT"))
            .collect();
        assert_eq!(reads.len(), 1, "{reads:?}");
        let read = &reads[0];
        assert!(
            read.contains("SELECT province, channel FROM serving.mart_a"),
            "the source's own statement is what the list reads: {read}"
        );
        assert!(read.contains(") AS src"), "{read}");
        // The only table the statement names is the source's own.
        assert!(
            !read.contains("serving.mart_b") && !read.contains("FROM serving.mart_a WHERE"),
            "{read}"
        );
    }

    /// QA `LH-BI-6-01` (`BI-47`, plan D8): naming the chart's mart does not
    /// take the masks and row filters away — the values are the masked ones,
    /// as on a board.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_masked_viewer_gets_the_masked_values_of_the_charts_own_mart(
        pool: PgPool,
    ) -> sqlx::Result<()> {
        governance::create_policy(
            &pool,
            &CreatePolicyInput {
                name: "values-own-mart-masking-test".to_owned(),
                kind: "Row filter".to_owned(),
                subjects: "Analyst".to_owned(),
                resources: "serving.mart_x".to_owned(),
                effect: "Permit with obligation".to_owned(),
                conditions: Some(
                    r#"{"roles":["Analyst"],"table":"serving.mart_x","mask":["email"]}"#.to_owned(),
                ),
                activate: true,
                owner: None,
            },
        )
        .await
        .expect("seeding the governing policy must succeed");
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_string_contains(
                "SELECT table, name, type FROM system.columns",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "meta": [
                    {"name": "table", "type": "String"},
                    {"name": "name", "type": "String"},
                    {"name": "type", "type": "String"},
                ],
                "data": [{"table": "mart_x", "name": "email", "type": "String"}],
                "rows": 1,
            })))
            .mount(&server)
            .await;
        // The policy engine's column resolution.
        Mock::given(method("POST"))
            .and(body_string_contains("default_kind"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "meta": [
                    {"name": "name", "type": "String"},
                    {"name": "default_kind", "type": "String"},
                    {"name": "default_expression", "type": "String"},
                ],
                "data": [{"name": "email", "default_kind": "", "default_expression": ""}],
                "rows": 1,
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_string_contains("replaceRegexpOne"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "meta": [{"name": "v", "type": "String"}],
                "data": [{"v": "***"}],
                "rows": 1,
            })))
            .mount(&server)
            .await;
        let ch = ChClient::new(server.uri(), "default".to_owned(), String::new());
        let obligations = PolicyEngineObligations::new(Some(&pool), &ch);
        let state = crate::state::AppState::without_a_database();

        let body = values_for_roles(
            &ch,
            ValuesQuery {
                column: Some("email".to_owned()),
                mart: Some("mart_x".to_owned()),
                ..ValuesQuery::default()
            },
            &[],
            (
                &["Analyst".to_owned()],
                &lakehouse_bi::access::Viewer::system(),
            ),
            &PlaceholderValues::none(),
            &obligations,
            &lakehouse_bi::grain::TimeContext::default(),
            &crate::routes::query::StatementGate::unrestricted(&state),
        )
        .await
        .expect("masked values still answer");

        assert_eq!(body["values"], serde_json::json!(["***"]));
        let reads: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .filter(|b| b.contains("DISTINCT"))
            .collect();
        assert_ne!(reads, [] as [std::string::String; 0]);
        for sql in &reads {
            assert!(
                sql.contains("replaceRegexpOne(toString(`email`)"),
                "the named mart's values are masked: {sql}"
            );
        }
        Ok(())
    }

    /// QA `LH-BI-6-01` (`BI-47`, plan D8): a column the chart's own relation
    /// does not have gives an empty list, and nothing is read for it.
    #[tokio::test]
    async fn a_column_the_charts_own_relation_does_not_have_gives_an_empty_list() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_string_contains(
                "SELECT table, name, type FROM system.columns",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "meta": [
                    {"name": "table", "type": "String"},
                    {"name": "name", "type": "String"},
                    {"name": "type", "type": "String"},
                ],
                "data": [{"table": "mart_a", "name": "visitors", "type": "UInt64"}],
                "rows": 1,
            })))
            .mount(&server)
            .await;
        let ch = ChClient::new(server.uri(), "default".to_owned(), String::new());
        let obligations = PolicyEngineObligations::new(None, &ch);
        let state = crate::state::AppState::without_a_database();

        let body = values_for_roles(
            &ch,
            ValuesQuery {
                column: Some("province".to_owned()),
                mart: Some("mart_a".to_owned()),
                ..ValuesQuery::default()
            },
            &[],
            (&[], &lakehouse_bi::access::Viewer::system()),
            &PlaceholderValues::none(),
            &obligations,
            &lakehouse_bi::grain::TimeContext::default(),
            &crate::routes::query::StatementGate::unrestricted(&state),
        )
        .await
        .expect("an absent column is an empty list, not an error");

        assert_eq!(body["values"], serde_json::json!([]));
        assert_eq!(body["truncated"], serde_json::json!(false));
        assert!(
            server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .all(|r| !String::from_utf8_lossy(&r.body).contains("DISTINCT")),
            "nothing was read for a column the relation does not have"
        );
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn a_search_over_a_masked_column_compares_the_masked_value_not_the_clear_one(
        pool: PgPool,
    ) -> sqlx::Result<()> {
        governance::create_policy(
            &pool,
            &CreatePolicyInput {
                name: "values-masking-search-test".to_owned(),
                kind: "Row filter".to_owned(),
                subjects: "Analyst".to_owned(),
                resources: "serving.mart_x".to_owned(),
                effect: "Permit with obligation".to_owned(),
                conditions: Some(
                    r#"{"roles":["Analyst"],"table":"serving.mart_x","mask":["email"]}"#.to_owned(),
                ),
                activate: true,
                owner: None,
            },
        )
        .await
        .expect("seeding the governing policy must succeed");
        let server = MockServer::start().await;
        // Which marts have the column.
        Mock::given(method("POST"))
            .and(body_string_contains("SELECT table FROM system.columns"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "meta": [{"name": "table", "type": "String"}],
                "data": [{"table": "mart_x"}],
                "rows": 1,
            })))
            .mount(&server)
            .await;
        // The policy engine's column resolution.
        Mock::given(method("POST"))
            .and(body_string_contains("default_kind"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "meta": [
                    {"name": "name", "type": "String"},
                    {"name": "default_kind", "type": "String"},
                    {"name": "default_expression", "type": "String"},
                ],
                "data": [
                    {"name": "email", "default_kind": "", "default_expression": ""},
                    {"name": "region", "default_kind": "", "default_expression": ""},
                ],
                "rows": 2,
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_string_contains("replaceRegexpOne"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "meta": [{"name": "v", "type": "String"}],
                "data": [{"v": "***"}],
                "rows": 1,
            })))
            .mount(&server)
            .await;
        let ch = ChClient::new(server.uri(), "default".to_owned(), String::new());
        let obligations = PolicyEngineObligations::new(Some(&pool), &ch);

        let state = crate::state::AppState::without_a_database();
        let body = values_for_roles(
            &ch,
            ValuesQuery {
                column: Some("email".to_owned()),
                q: Some("secret".to_owned()),
                ..ValuesQuery::default()
            },
            &[],
            (
                &["Analyst".to_owned()],
                &lakehouse_bi::access::Viewer::system(),
            ),
            &PlaceholderValues::none(),
            &obligations,
            &lakehouse_bi::grain::TimeContext::default(),
            &crate::routes::query::StatementGate::unrestricted(&state),
        )
        .await
        .expect("masked values still answer");

        assert_eq!(body["values"], serde_json::json!(["***"]));
        let reads: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .filter(|b| b.contains("DISTINCT"))
            .collect();
        assert_ne!(reads, [] as [std::string::String; 0]);
        for sql in &reads {
            // The search runs over the masked source, so typing a clear value
            // cannot confirm that it exists behind the mask.
            let mask = sql.find("replaceRegexpOne").expect("masked");
            let search = sql.find("'secret'").expect("search literal");
            assert!(
                mask < search,
                "the mask must wrap the column before the search: {sql}"
            );
        }
        Ok(())
    }

    /// BI-18·A review BLOCKER 1: a tile whose filter sits in an inner
    /// `SELECT *` (the shape built when a filtered column is also an output
    /// alias) still has its row filter and mask applied to the base table.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_tile_with_its_filter_in_an_inner_select_is_still_masked_and_row_filtered(
        pool: PgPool,
    ) -> sqlx::Result<()> {
        governance::create_policy(
            &pool,
            &CreatePolicyInput {
                name: "wrapped-tile-test".to_owned(),
                kind: "Row filter".to_owned(),
                subjects: "Analyst".to_owned(),
                resources: "serving.mart_x".to_owned(),
                effect: "Permit with obligation".to_owned(),
                conditions: Some(
                    r#"{"roles":["Analyst"],"table":"serving.mart_x","mask":["email"],"rowFilter":"region = 'north'"}"#
                        .to_owned(),
                ),
                activate: true,
                owner: None,
            },
        )
        .await
        .expect("seeding the governing policy must succeed");
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_string_contains("default_kind"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "meta": [
                    {"name": "name", "type": "String"},
                    {"name": "default_kind", "type": "String"},
                    {"name": "default_expression", "type": "String"},
                ],
                "data": [
                    {"name": "email", "default_kind": "", "default_expression": ""},
                    {"name": "region", "default_kind": "", "default_expression": ""},
                    {"name": "visitors", "default_kind": "", "default_expression": ""},
                ],
                "rows": 3,
            })))
            .mount(&server)
            .await;
        let ch = ChClient::new(server.uri(), "default".to_owned(), String::new());
        let obligations = PolicyEngineObligations::new(Some(&pool), &ch);
        let sql = "SELECT region, round(sum(visitors)) AS visitors FROM \
                   (SELECT * FROM serving.mart_x WHERE visitors >= 2000) AS flt \
                   GROUP BY region ORDER BY region LIMIT 20";

        let out = crate::policy_engine::rewrite_sql_for_roles(
            sql,
            &sqlparser::dialect::ClickHouseDialect {},
            crate::sql_rewrite::Engine::ClickHouse,
            &["Analyst".to_owned()],
            &PlaceholderValues::none(),
            &obligations,
        )
        .await
        .expect("the wrapped shape must rewrite");

        assert!(
            out.contains("region = 'north'"),
            "row filter missing: {out}"
        );
        assert!(out.contains("replaceRegexpOne"), "mask missing: {out}");
        assert!(out.contains("visitors >= 2000"), "tile filter lost: {out}");
        // The policy sits on the base table, i.e. inside the inner SELECT.
        let inner = out.find("AS flt").expect("wrapper kept");
        assert!(out.find("region = 'north'").unwrap() < inner, "{out}");
        Ok(())
    }
}

#[cfg(test)]
mod typed_filters {
    //! BI-18 part A: typed filters on the dashboard payload, and the filter
    //! value list's search / linking / truncation. A wiremock `ClickHouse`
    //! answers the store reads and records every statement it is sent; there
    //! is no Postgres, so no governance policy applies (the masking test
    //! lives in `values_enforcement`).

    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use lakehouse_clickhouse::ChClient;
    use lakehouse_core::ApiError;
    use serde_json::{Value, json};
    use wiremock::matchers::{body_string_contains, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::{
        DashboardQuery, GrainRequest, ValuesQuery, get_body, parse_filters_param, values_for_roles,
        values_select,
    };
    use crate::policy_engine::PolicyEngineObligations;
    use crate::sql_rewrite::PlaceholderValues;

    pub(super) async fn answer(
        server: &MockServer,
        statement_has: &str,
        meta: &[&str],
        data: Vec<Value>,
    ) {
        let meta: Vec<Value> = meta
            .iter()
            .map(|n| json!({ "name": n, "type": "String" }))
            .collect();
        let rows = data.len();
        Mock::given(method("POST"))
            .and(body_string_contains(statement_has))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "meta": meta, "data": data, "rows": rows })),
            )
            .mount(server)
            .await;
    }

    /// Anything not matched above (DDL, tile queries): success, no rows.
    pub(super) async fn answer_rest(server: &MockServer) {
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "meta": [], "data": [], "rows": 0 })),
            )
            .mount(server)
            .await;
    }

    pub(super) async fn statements(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .collect()
    }

    pub(super) fn chart_row(id: &str, board: &str, mart: &str, source: Option<&str>) -> Value {
        let mut spec = json!({
            "id": id, "title": id, "kind": "bar", "mart": mart,
            "sql": "SELECT 1", "x": "kab", "y": "visitors"
        });
        let mut def = json!({
            "title": id, "mart": mart, "kind": "bar",
            "dimension": "kab", "measures": ["visitors"]
        });
        if let Some(s) = source {
            spec["sqlSource"] = json!(s);
            def["sqlSource"] = json!(s);
        }
        json!({
            "id": id, "board": board, "created_by": "ui", "created_at": "2026-01-01 00:00:00",
            "spec_json": json!({ "spec": spec, "def": def, "hasYear": false }).to_string(),
        })
    }

    pub(super) fn mart_column_rows(table: &str, cols: &[(&str, &str)]) -> Vec<Value> {
        cols.iter()
            .map(|(name, ty)| json!({ "table": table, "name": name, "type": ty }))
            .collect()
    }

    pub(super) fn client(server: &MockServer) -> ChClient {
        ChClient::new(server.uri(), "default".to_owned(), String::new())
    }

    /// Board `b1`: a tile on `mart_a` (has `day`, `visitors`, `provinsi`,
    /// `kab`), one on `mart_b` (no `day`), one on SQL source `s_1`
    /// (`day`, `visitors`, `channel`).
    async fn mount_board(server: &MockServer) {
        answer(
            server,
            "FROM console.bi_chart FINAL",
            &["id", "board", "created_by", "created_at", "spec_json"],
            vec![
                chart_row("c_a", "b1", "mart_a", None),
                chart_row("c_b", "b1", "mart_b", None),
                chart_row("c_s", "b1", "", Some("s_1")),
            ],
        )
        .await;
        // The board exists: a dashboard the store does not list is a 404 now
        // (BI-19 part B1), as it is for a dashboard the caller may not see.
        answer(
            server,
            "FROM console.bi_board FINAL",
            &["id", "name"],
            vec![json!({ "id": "b1", "name": "Board one" })],
        )
        .await;
        answer(
            server,
            "FROM console.bi_source FINAL",
            &["id"],
            vec![json!({
                "id": "s_1", "title": "src", "sql": "SELECT day, visitors, channel FROM serving.mart_a",
                "columns_json": json!([
                    {"name": "day", "type": "Date"},
                    {"name": "visitors", "type": "UInt32"},
                    {"name": "channel", "type": "String"},
                ]).to_string(),
                "folder_id": "", "created_by": "u", "updated_at": "2026-01-01 00:00:00",
            })],
        )
        .await;
        let mut cols = mart_column_rows(
            "mart_a",
            &[
                ("day", "Date"),
                ("visitors", "UInt32"),
                ("provinsi", "String"),
                ("kab", "LowCardinality(String)"),
            ],
        );
        cols.extend(mart_column_rows(
            "mart_b",
            &[("visitors", "UInt32"), ("kab", "String")],
        ));
        answer(
            server,
            "SELECT table, name, type FROM system.columns",
            &["table", "name", "type"],
            cols,
        )
        .await;
    }

    async fn dashboard(server: &MockServer, filters: &str) -> Value {
        let ch = client(server);
        let obligations = PolicyEngineObligations::new(None, &ch);
        let q = DashboardQuery {
            board: Some("b1".to_owned()),
            year: None,
            filters: Some(filters.to_owned()),
            grain: None,
            params: None,
            fresh: None,
            only: None,
            strict_params: false,
        };
        let parsed = parse_filters_param(q.filters.as_deref()).expect("valid filters");
        let state = crate::state::AppState::without_a_database();
        get_body(
            &ch,
            &crate::routes::query::StatementGate::unrestricted(&state),
            &q,
            parsed,
            &[],
            &PlaceholderValues::none(),
            &obligations,
            (
                &lakehouse_bi::grain::TimeContext::default(),
                GrainRequest::Saved,
                &lakehouse_bi::access::Viewer::system(),
                &tokio::sync::Semaphore::new(crate::tile_pool::TILES_PER_PROCESS),
            ),
        )
        .await
        .expect("the payload builds")
    }

    /// Answers a tile query after 300 ms and records when it arrived, so a
    /// test can see how many tiles were in flight together.
    struct SlowTile {
        arrivals: std::sync::Arc<std::sync::Mutex<Vec<std::time::Instant>>>,
    }

    impl wiremock::Respond for SlowTile {
        fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
            let text = String::from_utf8_lossy(&request.body);
            if text.contains("mart_bad") {
                return ResponseTemplate::new(500).set_body_string("boom");
            }
            self.arrivals
                .lock()
                .expect("arrivals lock")
                .push(std::time::Instant::now());
            ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_millis(300))
                .set_body_json(json!({
                    "meta": [{ "name": "kab", "type": "String" }, { "name": "visitors", "type": "UInt32" }],
                    "data": [{ "kab": "a", "visitors": 1 }],
                    "rows": 1,
                }))
        }
    }

    /// BI-4 part A (plan D1/T1): twelve 300 ms tiles are answered in two
    /// rounds of six, in chart order, and a tile whose query fails does not
    /// fail the others.
    #[tokio::test]
    async fn twelve_slow_tiles_load_six_at_a_time_in_order_and_one_failure_stays_its_own() {
        let server = MockServer::start().await;
        let mut charts: Vec<Value> = (0..12)
            .map(|i| chart_row(&format!("c{i:02}"), "b1", "mart_a", None))
            .collect();
        charts[8] = chart_row("c08", "b1", "mart_bad", None);
        answer(
            &server,
            "FROM console.bi_chart FINAL",
            &["id", "board", "created_by", "created_at", "spec_json"],
            charts,
        )
        .await;
        // BI-19 x BI-4 (PR #250 CI): the board must exist; a dashboard the
        // store does not list is a 404 (BI-19 part B1), so an empty answer
        // here made the whole payload NotFound, not the tiles.
        answer(
            &server,
            "FROM console.bi_board FINAL",
            &["id", "name"],
            vec![json!({ "id": "b1", "name": "Board one" })],
        )
        .await;
        answer(&server, "FROM console.bi_source FINAL", &["id"], vec![]).await;
        let mut cols = mart_column_rows("mart_a", &[("visitors", "UInt32"), ("kab", "String")]);
        cols.extend(mart_column_rows(
            "mart_bad",
            &[("visitors", "UInt32"), ("kab", "String")],
        ));
        answer(
            &server,
            "SELECT table, name, type FROM system.columns",
            &["table", "name", "type"],
            cols,
        )
        .await;
        let arrivals = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        Mock::given(method("POST"))
            .and(body_string_contains("FROM serving.mart_"))
            .respond_with(SlowTile {
                arrivals: arrivals.clone(),
            })
            .mount(&server)
            .await;
        answer_rest(&server).await;

        let started = std::time::Instant::now();
        // A filter makes each tile send a statement of its own over its mart
        // (without one a stored chart sends its saved `SELECT 1`).
        let body = dashboard(
            &server,
            r#"[{"column":"visitors","op":"between","min":"0"}]"#,
        )
        .await;
        let took = started.elapsed();

        let results = body["results"].as_object().expect("results");
        let ids: Vec<&String> = results.keys().collect();
        let expected: Vec<String> = (0..12).map(|i| format!("c{i:02}")).collect();
        assert_eq!(ids, expected.iter().collect::<Vec<_>>(), "chart order");
        assert!(
            results["c08"].get("error").is_some(),
            "{:?}",
            results["c08"]
        );
        for id in expected.iter().filter(|id| *id != "c08") {
            assert!(
                results[id].get("error").is_none(),
                "{id}: {:?}",
                results[id]
            );
            assert_eq!(results[id]["rows"][0]["visitors"], 1, "{id}");
        }
        // Eleven 300 ms tiles one after another take 3.3 s.
        assert!(took < std::time::Duration::from_millis(1500), "{took:?}");
        let times = arrivals.lock().expect("arrivals lock").clone();
        assert_eq!(times.len(), 11, "every healthy tile asked once");
        let first = *times.iter().min().expect("a tile query");
        let in_first_wave = times
            .iter()
            .filter(|t| t.duration_since(first) < std::time::Duration::from_millis(200))
            .count();
        // Six start together; the 7th cannot start until one finishes (300 ms).
        // The failing tile (c08) is in the second wave, so the first has six.
        assert_eq!(in_first_wave, 6, "six tiles in the first wave");
    }

    #[test]
    fn a_malformed_filters_query_is_a_400_with_our_message_not_an_ignored_filter() {
        for bad in [
            "not json",
            r#"[{"column":"c","op":"regex","values":[]}]"#,
            r#"[{"column":"c","op":"between","min":"2024-02-30"}]"#,
            r#"[{"column":"bad col","values":["a"]}]"#,
            // BI-18 round two: `next` needs `n`, an exclusive end needs its
            // bound, `not_contains` needs text.
            r#"[{"column":"d","op":"relative","anchor":"next","unit":"day"}]"#,
            r#"[{"column":"d","op":"between","max":"3","minExclusive":true}]"#,
            r#"[{"column":"c","op":"not_contains"}]"#,
        ] {
            let err = parse_filters_param(Some(bad)).expect_err(bad);
            assert!(matches!(err, ApiError::BadRequest(_)), "{bad}");
        }
        assert!(parse_filters_param(None).unwrap().is_none());
        assert!(parse_filters_param(Some("  ")).unwrap().is_none());
        assert!(
            parse_filters_param(Some(
                r#"[{"column":"d","op":"relative","anchor":"next","n":7,"unit":"day","required":true},{"column":"p","op":"between","min":"5","minExclusive":true}]"#
            ))
            .unwrap()
            .is_some()
        );
        assert!(
            parse_filters_param(Some(r#"[{"column":"kab","values":["a"]}]"#))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn a_values_filter_on_a_column_named_v_is_applied_inside_the_relation() {
        // BI-18·A review BLOCKER 1: the output alias is `v`.
        let plain = values_select(
            "kab",
            "serving.m",
            None,
            vec!["x > 1".to_owned()],
            &["x".to_owned()],
        );
        assert_eq!(
            plain,
            "SELECT DISTINCT toString(kab) AS v FROM serving.m WHERE x > 1"
        );
        let wrapped = values_select(
            "kab",
            "serving.m",
            None,
            vec!["v > 1".to_owned()],
            &["v".to_owned()],
        );
        assert_eq!(
            wrapped,
            "SELECT DISTINCT toString(kab) AS v FROM (SELECT * FROM serving.m WHERE v > 1) AS flt"
        );
        let searched = values_select("v", "serving.m", Some("a"), Vec::new(), &[]);
        assert!(searched.contains("(SELECT * FROM serving.m WHERE positionCaseInsensitiveUTF8(toString(v), 'a') > 0) AS flt"), "{searched}");
    }

    #[tokio::test]
    async fn typed_filters_narrow_a_mart_tile_and_a_sql_source_tile() {
        let server = MockServer::start().await;
        mount_board(&server).await;
        answer_rest(&server).await;
        let body = dashboard(
            &server,
            r#"[{"column":"visitors","op":"between","min":"100"},
                {"column":"day","op":"relative","anchor":"last","n":30,"unit":"day"}]"#,
        )
        .await;

        let sent = statements(&server).await;
        let tile = |needle: &str| {
            sent.iter()
                .find(|s| s.contains(needle))
                .cloned()
                .unwrap_or_else(|| panic!("no statement for {needle}: {sent:?}"))
        };
        // BI-9: "today" is the date in the report time zone, not the server's.
        let range = "(day > subtractDays(toDate(now('Asia/Jakarta')), 30) AND day <= toDate(now('Asia/Jakarta')))";
        let mart_a = tile("FROM serving.mart_a WHERE");
        assert!(mart_a.contains("visitors >= 100"), "{mart_a}");
        assert!(mart_a.contains(range), "{mart_a}");
        let source = tile("AS src WHERE");
        assert!(source.contains("visitors >= 100"), "{source}");
        assert!(source.contains(range), "{source}");
        let mart_b = tile("FROM serving.mart_b WHERE");
        assert!(mart_b.contains("visitors >= 100"), "{mart_b}");
        assert!(!mart_b.contains("subtractDays"), "{mart_b}");
        // `mart_b` has no `day`: that tile gets the range only, and says so.
        assert_eq!(
            body["results"]["c_b"]["filtersSkipped"],
            json!([{ "column": "day", "reason": "no_column" }])
        );
        assert!(body["results"]["c_a"].get("filtersSkipped").is_none());
    }

    /// `SEC` review finding from BI-18·A: filter values holding backslashes
    /// and quotes reach `ClickHouse` as the literals they were, after the role
    /// rewrite, and the tile statement keeps its shape.
    #[tokio::test]
    async fn awkward_filter_values_survive_the_rewrite_on_every_tile() {
        let server = MockServer::start().await;
        mount_board(&server).await;
        answer_rest(&server).await;
        // A literal as the rewrite writes it: `\\` for a backslash, `\'` for a quote.
        let written = |v: &str| format!("'{}'", v.replace('\\', "\\\\").replace('\'', "\\'"));
        let values = ["x\\", "\\'", "a\\\\'b", "50%\\_"];
        let filters = json!([
            { "column": "kab", "values": values },
            { "column": "kab", "op": "contains", "text": "q\\" },
        ])
        .to_string();
        let _ = dashboard(&server, &filters).await;

        let list = values
            .iter()
            .map(|v| written(v))
            .collect::<Vec<_>>()
            .join(", ");
        let contains = written("q\\");
        let sent = statements(&server).await;
        let tiles: Vec<&String> = sent
            .iter()
            .filter(|s| s.contains("GROUP BY kab") && s.contains("WHERE kab IN"))
            .collect();
        assert_ne!(tiles, [] as [&std::string::String; 0]);
        for sql in tiles {
            assert!(sql.contains(&format!("kab IN ({list})")), "{sql}");
            assert!(
                sql.contains(&format!(
                    "positionCaseInsensitiveUTF8(toString(kab), {contains}) > 0"
                )),
                "{sql}"
            );
            assert_eq!(sql.matches("GROUP BY").count(), 1, "{sql}");
            assert_eq!(sql.matches("kab IN (").count(), 1, "{sql}");
        }
    }

    #[tokio::test]
    async fn a_filter_that_does_not_fit_the_column_type_is_reported_as_wrong_type() {
        let server = MockServer::start().await;
        mount_board(&server).await;
        answer_rest(&server).await;
        let body = dashboard(
            &server,
            r#"[{"column":"visitors","op":"contains","text":"1"}]"#,
        )
        .await;
        assert_eq!(
            body["results"]["c_a"]["filtersSkipped"],
            json!([{ "column": "visitors", "reason": "wrong_type" }])
        );
    }

    #[tokio::test]
    async fn filter_fields_list_every_column_the_board_reads_with_kind_and_tile_count() {
        let server = MockServer::start().await;
        mount_board(&server).await;
        answer_rest(&server).await;
        let body = dashboard(&server, "[]").await;
        let fields = body["filterFields"].as_array().unwrap();
        let find = |name: &str| fields.iter().find(|f| f["column"] == name).cloned();
        // `visitors` is a measure, not a dimension: it is offered all the same.
        assert_eq!(
            find("visitors"),
            Some(json!({ "column": "visitors", "kind": "number", "tiles": 3 }))
        );
        assert_eq!(
            find("day"),
            Some(json!({ "column": "day", "kind": "date", "tiles": 2 }))
        );
        // A source-only column is offered too.
        assert_eq!(
            find("channel"),
            Some(json!({ "column": "channel", "kind": "text", "tiles": 1 }))
        );
        assert_eq!(
            find("kab"),
            Some(json!({ "column": "kab", "kind": "text", "tiles": 2 }))
        );
        // The legacy list is still there for older consoles.
        assert!(body["filterColumns"].is_array());
    }

    #[tokio::test]
    async fn the_saved_default_is_reported_apart_from_the_filters_in_force() {
        let server = MockServer::start().await;
        answer(
            &server,
            "FROM console.bi_board FINAL",
            &["id", "name", "filters_json"],
            vec![json!({
                "id": "b1", "name": "B",
                "filters_json": r#"[{"column":"kab","values":["Ubud"]}]"#,
            })],
        )
        .await;
        mount_board(&server).await;
        answer_rest(&server).await;
        let body = dashboard(
            &server,
            r#"[{"column":"visitors","op":"between","min":"5"}]"#,
        )
        .await;
        assert_eq!(body["filters"][0]["column"], "visitors");
        assert_eq!(
            body["defaultFilters"],
            json!([{ "column": "kab", "values": ["Ubud"] }])
        );
    }

    fn values_query(column: &str) -> ValuesQuery {
        ValuesQuery {
            column: Some(column.to_owned()),
            ..ValuesQuery::default()
        }
    }

    async fn run_values(server: &MockServer, q: ValuesQuery) -> Result<Value, ApiError> {
        let ch = client(server);
        let obligations = PolicyEngineObligations::new(None, &ch);
        let state = crate::state::AppState::without_a_database();
        values_for_roles(
            &ch,
            q,
            &[],
            (&[], &lakehouse_bi::access::Viewer::system()),
            &PlaceholderValues::none(),
            &obligations,
            &lakehouse_bi::grain::TimeContext::default(),
            &crate::routes::query::StatementGate::unrestricted(&state),
        )
        .await
    }

    /// The statements that read values (`DISTINCT`), after the role rewrite.
    async fn value_reads(server: &MockServer) -> Vec<String> {
        statements(server)
            .await
            .into_iter()
            .filter(|s| s.contains("DISTINCT"))
            .collect()
    }

    async fn mount_marts_with(server: &MockServer, tables: &[&str]) {
        answer(
            server,
            "SELECT table FROM system.columns",
            &["table"],
            tables.iter().map(|t| json!({ "table": t })).collect(),
        )
        .await;
    }

    #[tokio::test]
    async fn a_values_search_is_a_case_insensitive_substring_with_the_text_as_one_literal() {
        let server = MockServer::start().await;
        mount_marts_with(&server, &["mart_a"]).await;
        answer(&server, "DISTINCT", &["v"], vec![json!({ "v": "50%_x" })]).await;
        // Covers a search text holding `%`, `_`, a quote and backslashes (one
        // before the quote, one at the end): the text reaches ClickHouse as
        // one literal with its value intact after the role rewrite, and the
        // statement keeps its shape (`SEC` review finding from BI-18·A).
        let needle = "50%_\\'x\\";
        let body = run_values(
            &server,
            ValuesQuery {
                q: Some(needle.to_owned()),
                ..values_query("kab")
            },
        )
        .await
        .unwrap();
        assert_eq!(body["values"], json!(["50%_x"]));
        // The rewrite writes a literal in its own escaping (`\\` and `\'`).
        let literal = "'50%_\\\\\\'x\\\\'";
        let reads = value_reads(&server).await;
        assert_ne!(reads, [] as [std::string::String; 0]);
        for sql in &reads {
            assert!(sql.contains("positionCaseInsensitiveUTF8"), "{sql}");
            assert!(sql.contains(literal), "{sql} lacks {literal}");
            assert_eq!(
                sql.matches("positionCaseInsensitiveUTF8").count(),
                1,
                "{sql}"
            );
            assert!(!sql.contains("LIKE"), "no wildcard matching: {sql}");
        }
    }

    #[tokio::test]
    async fn a_values_search_longer_than_200_characters_is_a_400() {
        let server = MockServer::start().await;
        let err = run_values(
            &server,
            ValuesQuery {
                q: Some("x".repeat(201)),
                ..values_query("kab")
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ApiError::BadRequest(_)));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_value_list_is_cut_at_200_and_says_so_only_when_there_were_more() {
        for (rows, truncated, returned) in [(201, true, 200), (200, false, 200), (3, false, 3)] {
            let server = MockServer::start().await;
            mount_marts_with(&server, &["mart_a"]).await;
            answer(
                &server,
                "DISTINCT",
                &["v"],
                (0..rows)
                    .map(|i| json!({ "v": format!("v{i:03}") }))
                    .collect(),
            )
            .await;
            let body = run_values(&server, values_query("kab")).await.unwrap();
            assert_eq!(body["truncated"], truncated, "{rows} rows");
            assert_eq!(body["values"].as_array().unwrap().len(), returned);
            let reads = value_reads(&server).await;
            assert!(reads.iter().all(|s| s.contains("LIMIT 201")), "{reads:?}");
        }
    }

    #[tokio::test]
    async fn another_active_filter_narrows_the_list_and_the_filter_on_the_column_itself_is_ignored()
    {
        let server = MockServer::start().await;
        mount_board(&server).await;
        answer(&server, "DISTINCT", &["v"], vec![json!({ "v": "Ubud" })]).await;
        answer_rest(&server).await;
        let body = run_values(
            &server,
            ValuesQuery {
                board: Some("b1".to_owned()),
                filters: Some(
                    r#"[{"column":"provinsi","values":["Bali"]},
                        {"column":"kab","values":["Ignored"]}]"#
                        .to_owned(),
                ),
                ..values_query("kab")
            },
        )
        .await
        .unwrap();
        assert_eq!(body["values"], json!(["Ubud"]));
        let reads = value_reads(&server).await;
        assert_ne!(reads, [] as [std::string::String; 0]);
        // `mart_a` has `provinsi`, so it is narrowed; `mart_b` lacks it and
        // is read whole.
        assert!(
            reads
                .iter()
                .any(|s| s.contains("provinsi IN ('Bali')") && s.contains("mart_a")),
            "{reads:?}"
        );
        assert!(reads.iter().all(|s| !s.contains("Ignored")), "{reads:?}");
    }

    #[tokio::test]
    async fn a_malformed_linked_filter_on_the_values_endpoint_is_a_400() {
        let server = MockServer::start().await;
        let err = run_values(
            &server,
            ValuesQuery {
                board: Some("b1".to_owned()),
                filters: Some("nope".to_owned()),
                ..values_query("kab")
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ApiError::BadRequest(_)));
    }

    #[tokio::test]
    async fn a_column_only_a_sql_source_returns_is_listed_through_the_source_guard() {
        let server = MockServer::start().await;
        mount_board(&server).await;
        answer(&server, "DISTINCT", &["v"], vec![json!({ "v": "email" })]).await;
        answer_rest(&server).await;
        let body = run_values(
            &server,
            ValuesQuery {
                board: Some("b1".to_owned()),
                ..values_query("channel")
            },
        )
        .await
        .unwrap();
        assert_eq!(body["values"], json!(["email"]));
        let reads = value_reads(&server).await;
        assert_eq!(reads.len(), 1, "only the source has `channel`: {reads:?}");
        assert!(reads[0].contains("AS src"), "{}", reads[0]);
        assert!(
            reads[0].contains("SETTINGS"),
            "source caps ride along: {}",
            reads[0]
        );
    }

    #[tokio::test]
    async fn a_source_the_sql_guard_refuses_is_left_out_of_the_value_list() {
        let server = MockServer::start().await;
        answer(
            &server,
            "FROM console.bi_chart FINAL",
            &["id", "board", "created_by", "created_at", "spec_json"],
            vec![chart_row("c_s", "b1", "", Some("s_1"))],
        )
        .await;
        answer(
            &server,
            "FROM console.bi_source FINAL",
            &["id"],
            vec![json!({
                "id": "s_1", "title": "bad", "sql": "DROP TABLE serving.mart_a",
                "columns_json": json!([{"name": "channel", "type": "String"}]).to_string(),
                "folder_id": "", "created_by": "u", "updated_at": "2026-01-01 00:00:00",
            })],
        )
        .await;
        answer(
            &server,
            "SELECT table, name, type FROM system.columns",
            &["table", "name", "type"],
            vec![],
        )
        .await;
        answer_rest(&server).await;
        let body = run_values(
            &server,
            ValuesQuery {
                board: Some("b1".to_owned()),
                ..values_query("channel")
            },
        )
        .await
        .unwrap();
        assert_eq!(body["values"], json!([]));
        assert_eq!(value_reads(&server).await, [] as [std::string::String; 0]);
    }
}

#[cfg(test)]
mod records_pages {
    //! BI-18·B: the records list is paged, counted, filtered and works on a
    //! SQL source. A wiremock `ClickHouse` answers and records every
    //! statement; there is no Postgres, so the masking test stays in
    //! `records_enforcement`.

    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use lakehouse_clickhouse::ChClient;
    use lakehouse_core::ApiError;
    use serde_json::{Value, json};
    use wiremock::matchers::{body_string_contains, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::{RecordsQuery, records_for_roles};
    use crate::policy_engine::PolicyEngineObligations;
    use crate::sql_rewrite::PlaceholderValues;

    async fn answer(server: &MockServer, statement_has: &str, data: Vec<Value>) {
        let rows = data.len();
        Mock::given(method("POST"))
            .and(body_string_contains(statement_has))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({ "meta": [{"name": "n", "type": "String"}], "data": data, "rows": rows }),
            ))
            .mount(server)
            .await;
    }

    /// Anything not matched above (the store's DDL): success, no rows.
    async fn answer_rest(server: &MockServer) {
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "meta": [], "data": [], "rows": 0 })),
            )
            .mount(server)
            .await;
    }

    /// A mart `mart_x` (`region` text, `visitors` number) with a page of rows
    /// and a total of 120; every other statement answers with no rows.
    async fn mount_mart(server: &MockServer) {
        answer(server, "count() AS n", vec![json!({ "n": "120" })]).await;
        answer(
            server,
            "FROM serving.mart_x",
            vec![json!({ "region": "north" }), json!({ "region": "north" })],
        )
        .await;
        answer(
            server,
            "FROM system.columns",
            vec![
                json!({ "name": "region", "type": "String" }),
                json!({ "name": "visitors", "type": "UInt32" }),
            ],
        )
        .await;
        // BI-8: a column the relation lacks is looked up among the source's
        // calculated fields before it is refused; `console` covers that read
        // of `console.bi_field` and the table bootstrap before it, with none.
        answer(server, "console", vec![]).await;
    }

    async fn statements(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .collect()
    }

    /// The row statement and the count statement the route sent.
    async fn page_and_count(server: &MockServer) -> (String, String) {
        let all = statements(server).await;
        let rows = all.iter().find(|s| s.contains("ORDER BY ALL")).unwrap();
        let count = all.iter().find(|s| s.contains("count() AS n")).unwrap();
        (rows.clone(), count.clone())
    }

    fn mart_query(column: Option<&str>, value: Option<&str>) -> RecordsQuery {
        RecordsQuery {
            mart: Some("mart_x".to_owned()),
            column: column.map(ToOwned::to_owned),
            value: value.map(ToOwned::to_owned),
            ..RecordsQuery::default()
        }
    }

    async fn run(server: &MockServer, q: RecordsQuery) -> Result<Value, ApiError> {
        let ch = ChClient::new(server.uri(), "default".to_owned(), String::new());
        let obligations = PolicyEngineObligations::new(None, &ch);
        let state = crate::state::AppState::without_a_database();
        records_for_roles(
            &ch,
            q,
            (&[], &lakehouse_bi::access::Viewer::system()),
            &PlaceholderValues::none(),
            &obligations,
            &lakehouse_bi::grain::TimeContext::default(),
            &crate::routes::query::StatementGate::unrestricted(&state),
        )
        .await
    }

    #[tokio::test]
    async fn a_mart_answers_a_page_and_the_total_and_offset_moves_the_page() {
        let server = MockServer::start().await;
        mount_mart(&server).await;
        let q = RecordsQuery {
            offset: Some("100".to_owned()),
            ..mart_query(Some("region"), Some("north"))
        };

        let body = run(&server, q).await.unwrap();

        assert_eq!(body["total"], 120);
        assert_eq!(body["limit"], 50);
        assert_eq!(body["offset"], 100);
        assert_eq!(body["rows"].as_array().unwrap().len(), 2);
        let (rows, count) = page_and_count(&server).await;
        assert!(rows.contains("LIMIT 50 OFFSET 100"), "{rows}");
        assert!(rows.contains("region = 'north'"), "{rows}");
        assert!(count.contains("region = 'north'"), "{count}");
    }

    #[tokio::test]
    async fn a_limit_over_the_page_size_is_clamped() {
        let server = MockServer::start().await;
        mount_mart(&server).await;
        let q = RecordsQuery {
            limit: Some("500".to_owned()),
            ..mart_query(Some("region"), Some("north"))
        };

        let body = run(&server, q).await.unwrap();

        assert_eq!(body["limit"], 50);
        let (rows, _) = page_and_count(&server).await;
        assert!(rows.contains("LIMIT 50 OFFSET 0"), "{rows}");
    }

    #[tokio::test]
    async fn the_active_filters_are_in_both_the_row_and_the_count_statement() {
        let server = MockServer::start().await;
        mount_mart(&server).await;
        let q = RecordsQuery {
            filters: Some(r#"[{"column":"visitors","op":"between","min":"7"}]"#.to_owned()),
            ..mart_query(Some("region"), Some("north"))
        };

        run(&server, q).await.unwrap();

        let (rows, count) = page_and_count(&server).await;
        assert!(rows.contains("visitors >= 7"), "{rows}");
        assert!(count.contains("visitors >= 7"), "{count}");
    }

    #[tokio::test]
    async fn a_filter_the_relation_cannot_honour_is_reported_not_applied() {
        let server = MockServer::start().await;
        mount_mart(&server).await;
        let q = RecordsQuery {
            filters: Some(r#"[{"column":"absent","values":["a"]}]"#.to_owned()),
            ..mart_query(None, None)
        };

        let body = run(&server, q).await.unwrap();

        assert_eq!(body["filtersSkipped"][0]["column"], "absent");
        let (rows, _) = page_and_count(&server).await;
        assert!(!rows.contains("absent"), "{rows}");
    }

    #[tokio::test]
    async fn a_whole_tile_needs_no_column_or_value() {
        let server = MockServer::start().await;
        mount_mart(&server).await;

        let body = run(&server, mart_query(None, None)).await.unwrap();

        assert_eq!(body["total"], 120);
        assert!(body["value"].is_null());
        let (rows, _) = page_and_count(&server).await;
        assert!(!rows.contains("WHERE"), "{rows}");
    }

    fn rows_query(columns: &str, sort: Option<(&str, &str)>) -> RecordsQuery {
        RecordsQuery {
            mart: Some("mart_x".to_owned()),
            columns: Some(columns.to_owned()),
            sort_column: sort.map(|(c, _)| c.to_owned()),
            sort_dir: sort.map(|(_, d)| d.to_owned()),
            ..RecordsQuery::default()
        }
    }

    #[tokio::test]
    async fn a_raw_table_page_lists_its_columns_sorted_with_the_filters_and_a_total() {
        let server = MockServer::start().await;
        mount_mart(&server).await;
        let q = RecordsQuery {
            offset: Some("50".to_owned()),
            filters: Some(r#"[{"column":"visitors","op":"between","min":"7"}]"#.to_owned()),
            ..rows_query("region,visitors", Some(("visitors", "desc")))
        };

        let body = run(&server, q).await.unwrap();

        assert_eq!(body["total"], 120);
        assert_eq!(body["offset"], 50);
        let all = statements(&server).await;
        let rows = all
            .iter()
            .find(|s| s.contains("LIMIT 50 OFFSET 50"))
            .unwrap();
        assert!(
            rows.contains("SELECT region, visitors FROM serving.mart_x WHERE visitors >= 7 ORDER BY visitors DESC, region, visitors"),
            "{rows}"
        );
        let count = all.iter().find(|s| s.contains("count() AS n")).unwrap();
        assert!(count.contains("visitors >= 7"), "{count}");
    }

    #[tokio::test]
    async fn a_raw_table_page_refuses_a_column_the_relation_lacks_and_a_drill_beside_it() {
        let server = MockServer::start().await;
        mount_mart(&server).await;
        for q in [
            rows_query("region,absent", None),
            rows_query("", None),
            rows_query("region", Some(("absent", "asc"))),
            rows_query("region", Some(("region", "sideways"))),
            RecordsQuery {
                column: Some("region".to_owned()),
                value: Some("north".to_owned()),
                ..rows_query("region", None)
            },
        ] {
            let err = run(&server, q).await.unwrap_err();
            assert!(matches!(err, ApiError::BadRequest(_)), "{err:?}");
        }
        assert!(
            !statements(&server)
                .await
                .iter()
                .any(|s| s.contains("serving.mart_x")),
            "nothing may reach the data when the request is refused"
        );
    }

    #[tokio::test]
    async fn a_column_without_a_value_is_a_400() {
        let server = MockServer::start().await;
        mount_mart(&server).await;

        let err = run(&server, mart_query(Some("region"), None))
            .await
            .unwrap_err();

        assert!(matches!(err, ApiError::BadRequest(ref m) if m == "column and value go together"));
    }

    #[tokio::test]
    async fn a_column_the_relation_lacks_is_a_400_with_our_message() {
        let server = MockServer::start().await;
        mount_mart(&server).await;

        let err = run(&server, mart_query(Some("nope"), Some("x")))
            .await
            .unwrap_err();

        assert!(
            matches!(err, ApiError::BadRequest(ref m) if m == "column 'nope' does not exist"),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn an_offset_that_is_not_a_number_is_a_400() {
        let server = MockServer::start().await;
        mount_mart(&server).await;
        let q = RecordsQuery {
            offset: Some("-1".to_owned()),
            ..mart_query(None, None)
        };

        let err = run(&server, q).await.unwrap_err();

        assert!(matches!(err, ApiError::BadRequest(ref m) if m.starts_with("offset ")));
    }

    #[tokio::test]
    async fn a_value_with_a_quote_and_a_backslash_is_one_escaped_literal() {
        let server = MockServer::start().await;
        mount_mart(&server).await;

        run(&server, mart_query(Some("region"), Some(r"a'b\c")))
            .await
            .unwrap();

        let (rows, count) = page_and_count(&server).await;
        // The policy rewrite re-prints the literal with ClickHouse's backslash
        // escapes; `'a\'b\\c'` is the same value `a'b\c`.
        assert!(rows.contains(r"region = 'a\'b\\c'"), "{rows}");
        assert!(count.contains(r"region = 'a\'b\\c'"), "{count}");
    }

    #[tokio::test]
    async fn a_sql_source_answers_a_page_and_a_total_through_its_own_guarded_sql() {
        let server = MockServer::start().await;
        answer(&server, "count() AS n", vec![json!({ "n": "9" })]).await;
        answer(&server, "AS src", vec![json!({ "channel": "web" })]).await;
        answer(
            &server,
            "FROM console.bi_source FINAL",
            vec![json!({
                "id": "s_1", "title": "src",
                "sql": "SELECT channel FROM serving.mart_x",
                "columns_json": json!([{"name": "channel", "type": "String"}]).to_string(),
                "folder_id": "", "created_by": "u", "updated_at": "2026-01-01 00:00:00",
            })],
        )
        .await;
        answer_rest(&server).await;
        let q = RecordsQuery {
            sql_source: Some("s_1".to_owned()),
            column: Some("channel".to_owned()),
            value: Some("web".to_owned()),
            ..RecordsQuery::default()
        };

        let body = run(&server, q).await.unwrap();

        assert_eq!(body["total"], 9);
        assert_eq!(body["sqlSource"], "s_1");
        let (rows, count) = page_and_count(&server).await;
        assert!(rows.contains("channel = 'web'"), "{rows}");
        // The source's cap rides on the count too.
        assert!(count.contains("max_execution_time = 60"), "{count}");
        assert!(rows.contains("max_execution_time = 60"), "{rows}");
    }

    /// `query-parameters.md` decision 15: a stored source whose SQL holds a placeholder (saved before
    /// the refusal existed) is not run for a record list: the source gate
    /// refuses it like any other source that no longer passes. The
    /// placeholder is in quotes, the one spelling the engine parser accepts,
    /// so only the placeholder refusal can stop this source.
    #[tokio::test]
    async fn a_sql_source_with_a_placeholder_is_refused_and_runs_nothing() {
        let server = MockServer::start().await;
        answer(
            &server,
            "FROM console.bi_source FINAL",
            vec![json!({
                "id": "s_param", "title": "src",
                "sql": "SELECT channel FROM serving.mart_x WHERE channel = '{{channel}}'",
                "columns_json": json!([{"name": "channel", "type": "String"}]).to_string(),
                "folder_id": "", "created_by": "u", "updated_at": "2026-01-01 00:00:00",
            })],
        )
        .await;
        answer_rest(&server).await;
        let q = RecordsQuery {
            sql_source: Some("s_param".to_owned()),
            ..RecordsQuery::default()
        };

        let err = run(&server, q).await.unwrap_err();

        assert!(
            matches!(&err, ApiError::Unprocessable(m)
                if m == "this chart's SQL source no longer passes the SQL check"),
            "{err:?}"
        );
        assert!(
            statements(&server)
                .await
                .iter()
                .all(|s| !s.contains("AS src") && !s.contains("ORDER BY ALL")),
            "the source's SQL must not be sent"
        );
    }

    #[tokio::test]
    async fn a_deleted_sql_source_is_a_404_of_ours_and_runs_nothing_else() {
        let server = MockServer::start().await;
        answer(&server, "FROM console.bi_source FINAL", vec![]).await;
        answer_rest(&server).await;
        let q = RecordsQuery {
            sql_source: Some("s_gone".to_owned()),
            ..RecordsQuery::default()
        };

        let err = run(&server, q).await.unwrap_err();

        assert!(matches!(err, ApiError::NotFound(_)), "{err:?}");
        assert!(
            statements(&server)
                .await
                .iter()
                .all(|s| !s.contains("ORDER BY ALL"))
        );
    }

    // ── BI-6: the chart's own filters narrow its record list ────────────

    /// A stored bar chart on `mart_x` that filters `region` to `north` and
    /// `south` itself.
    fn own_filter_chart(mart: &str, filters: &Value) -> Value {
        let spec = json!({
            "id": "u_own", "title": "t", "kind": "bar", "mart": mart,
            "sql": "SELECT stored", "x": "region", "y": "visitors"
        });
        let def = json!({
            "title": "t", "mart": mart, "kind": "bar", "dimension": "region",
            "measures": ["visitors"], "filters": filters,
        });
        json!({
            "id": "u_own", "board": "b1", "created_by": "ui", "created_at": "2026-01-01 00:00:00",
            "spec_json": json!({ "spec": spec, "def": def, "hasYear": false }).to_string(),
        })
    }

    async fn mount_chart(server: &MockServer, chart: Value) {
        Mock::given(method("POST"))
            .and(body_string_contains("FROM console.bi_chart FINAL"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "meta": [
                    {"name": "id", "type": "String"}, {"name": "board", "type": "String"},
                    {"name": "created_by", "type": "String"}, {"name": "created_at", "type": "String"},
                    {"name": "spec_json", "type": "String"},
                ],
                "data": [chart], "rows": 1,
            })))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn the_records_of_a_tile_carry_its_own_filters_ahead_of_the_dashboards() {
        let server = MockServer::start().await;
        mount_chart(
            &server,
            own_filter_chart(
                "mart_x",
                &json!([{"column": "region", "values": ["north", "south"]}]),
            ),
        )
        .await;
        mount_mart(&server).await;
        let q = RecordsQuery {
            chart: Some("u_own".to_owned()),
            filters: Some(r#"[{"column":"region","values":["south","west"]}]"#.to_owned()),
            ..mart_query(Some("region"), Some("south"))
        };

        let body = run(&server, q).await.unwrap();

        assert_eq!(body["total"], 120);
        let (rows, count) = page_and_count(&server).await;
        for statement in [&rows, &count] {
            assert!(
                statement.contains(
                    "region = 'south' AND region IN ('north', 'south') AND region IN ('south', 'west')"
                ),
                "{statement}"
            );
        }
    }

    /// BI-7: a tile that joins another table lists the joined relation, so the
    /// joined columns are there and every table is read by the statement the
    /// role rewrite governs.
    #[tokio::test]
    async fn the_records_of_a_joined_tile_read_the_joined_relation_with_its_columns() {
        let server = MockServer::start().await;
        let mut chart = own_filter_chart("mart_x", &json!([]));
        let mut stored: Value = serde_json::from_str(chart["spec_json"].as_str().unwrap()).unwrap();
        stored["def"]["joins"] = json!([{
            "mart": "mart_y", "type": "left",
            "on": [{"left": "region", "op": "=", "right": "region"}],
        }]);
        chart["spec_json"] = json!(stored.to_string());
        mount_chart(&server, chart).await;
        // The all-marts read comes first so it wins over the single-mart answer.
        answer(
            &server,
            "SELECT table, name, type FROM system.columns",
            vec![
                json!({ "table": "mart_x", "name": "region", "type": "String" }),
                json!({ "table": "mart_x", "name": "visitors", "type": "UInt32" }),
                json!({ "table": "mart_y", "name": "region", "type": "String" }),
                json!({ "table": "mart_y", "name": "cap", "type": "UInt32" }),
            ],
        )
        .await;
        mount_mart(&server).await;
        let q = RecordsQuery {
            chart: Some("u_own".to_owned()),
            column: Some("mart_y__cap".to_owned()),
            value: Some("7".to_owned()),
            ..mart_query(None, None)
        };

        let body = run(&server, q).await.unwrap();

        assert_eq!(body["total"], 120);
        let (rows, count) = page_and_count(&server).await;
        for statement in [&rows, &count] {
            assert!(
                statement
                    .contains("LEFT JOIN serving.mart_y AS __jn1 ON __jn0.region = __jn1.region"),
                "{statement}"
            );
            assert!(statement.contains("mart_y__cap = '7'"), "{statement}");
            assert!(statement.contains("join_use_nulls = 1"), "{statement}");
        }
    }

    #[tokio::test]
    async fn a_tile_that_reads_other_data_than_the_query_names_is_refused() {
        let server = MockServer::start().await;
        mount_chart(
            &server,
            own_filter_chart(
                "mart_other",
                &json!([{"column": "region", "values": ["north"]}]),
            ),
        )
        .await;
        mount_mart(&server).await;
        let q = RecordsQuery {
            chart: Some("u_own".to_owned()),
            ..mart_query(None, None)
        };

        let err = run(&server, q).await.unwrap_err();

        assert!(matches!(err, ApiError::BadRequest(_)), "{err:?}");
    }

    #[tokio::test]
    async fn a_tile_filter_that_no_longer_applies_is_refused_not_dropped() {
        let server = MockServer::start().await;
        mount_chart(
            &server,
            own_filter_chart("mart_x", &json!([{"column": "gone", "values": ["north"]}])),
        )
        .await;
        mount_mart(&server).await;
        let q = RecordsQuery {
            chart: Some("u_own".to_owned()),
            ..mart_query(None, None)
        };

        let err = run(&server, q).await.unwrap_err();

        assert!(matches!(err, ApiError::Unprocessable(_)), "{err:?}");
        // Nothing was read: no page and no count went to the engine.
        let all = statements(&server).await;
        assert!(!all.iter().any(|s| s.contains("ORDER BY ALL")), "{all:?}");
    }

    #[tokio::test]
    async fn a_tile_that_does_not_exist_is_a_404() {
        let server = MockServer::start().await;
        mount_mart(&server).await;
        let q = RecordsQuery {
            chart: Some("u_missing".to_owned()),
            ..mart_query(None, None)
        };

        let err = run(&server, q).await.unwrap_err();

        assert!(matches!(err, ApiError::NotFound(_)), "{err:?}");
    }
}

#[cfg(test)]
mod time_grain {
    //! BI-9: the dashboard's grain switch, the board's saved grain, the
    //! `truncated` and `grainSkipped` tile marks, and records by bucket. A
    //! wiremock `ClickHouse` answers the store reads and records every
    //! statement it is sent (no Postgres, so no governance policy applies).

    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use lakehouse_bi::grain::{Grain, TimeContext, WeekStart};
    use lakehouse_clickhouse::ChClient;
    use lakehouse_core::ApiError;
    use serde_json::{Value, json};
    use wiremock::matchers::{body_string_contains, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::{
        DashboardQuery, GrainRequest, RecordsQuery, get_body, parse_grain_param, records_for_roles,
    };
    use crate::policy_engine::PolicyEngineObligations;
    use crate::sql_rewrite::PlaceholderValues;

    async fn answer(
        server: &MockServer,
        statement_has: &str,
        meta: &[(&str, &str)],
        data: Vec<Value>,
    ) {
        let meta: Vec<Value> = meta
            .iter()
            .map(|(n, t)| json!({ "name": n, "type": t }))
            .collect();
        let rows = data.len();
        Mock::given(method("POST"))
            .and(body_string_contains(statement_has))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "meta": meta, "data": data, "rows": rows })),
            )
            .mount(server)
            .await;
    }

    fn chart_row(id: &str, grain: &str, kind: &str, dimension: &str) -> Value {
        chart_row_with(id, Some(grain), kind, dimension)
    }

    /// QA `LH-BI-9-05` (`BI-50`, plan T4): a stored chart whose definition
    /// carries no `grain` key at all, which is exactly a chart with no date
    /// grouping for the dashboard's control to change.
    fn chart_row_without_grain(id: &str, kind: &str, dimension: &str) -> Value {
        chart_row_with(id, None, kind, dimension)
    }

    fn chart_row_with(id: &str, grain: Option<&str>, kind: &str, dimension: &str) -> Value {
        let spec = json!({
            "id": id, "title": id, "kind": kind, "mart": "mart_a",
            "sql": "SELECT stored", "x": dimension, "y": "visitors"
        });
        let mut def = json!({
            "title": id, "mart": "mart_a", "kind": kind, "dimension": dimension,
            "measures": ["visitors"], "limit": 3, "order": "none",
        });
        if let Some(grain) = grain {
            def["grain"] = json!(grain);
        }
        json!({
            "id": id, "board": "b1", "created_by": "ui", "created_at": "2026-01-01 00:00:00",
            "spec_json": json!({ "spec": spec, "def": def, "hasYear": false }).to_string(),
        })
    }

    /// Board `b1` with a day-grained line, a month-grained bar on a plain
    /// date, and a day-of-week bar; `mart_a` has a `Date` `day` and a
    /// `DateTime` `seen_at`.
    async fn mount_board(server: &MockServer, board_grain: &str) {
        mount_board_with(
            server,
            board_grain,
            vec![
                chart_row("c_line", "day", "line", "day"),
                chart_row("c_month", "month", "bar", "day"),
                chart_row("c_dow", "day_of_week", "bar", "day"),
            ],
            vec![
                json!({"table": "mart_a", "name": "day", "type": "Date"}),
                json!({"table": "mart_a", "name": "seen_at", "type": "DateTime"}),
                json!({"table": "mart_a", "name": "visitors", "type": "UInt32"}),
            ],
        )
        .await;
    }

    /// [`mount_board`] with a board of the caller's own charts and columns
    /// (`BI-50`, plan T4): the stored charts are `charts`, and `columns` is what
    /// `FROM system.columns` answers for the marts.
    async fn mount_board_with(
        server: &MockServer,
        board_grain: &str,
        charts: Vec<Value>,
        columns: Vec<Value>,
    ) {
        answer(
            server,
            "FROM console.bi_chart FINAL",
            &[
                ("id", "String"),
                ("board", "String"),
                ("created_by", "String"),
                ("created_at", "String"),
                ("spec_json", "String"),
            ],
            charts,
        )
        .await;
        answer(
            server,
            "FROM console.bi_board FINAL",
            &[("id", "String")],
            vec![json!({
                "id": "b1", "name": "B", "description": "", "created_by": "", "layout_json": "{}",
                "filters_json": "[]", "public_token": "", "embed_enabled": 0, "folder_id": "",
                "embed_revoked_before": "0", "embed_revoked_jti_json": "[]",
                "embed_origins_json": "[]", "refresh_seconds": 0, "grain": board_grain,
                "created_at": "2026-01-01 00:00:00",
            })],
        )
        .await;
        answer(
            server,
            "SELECT table, name, type FROM system.columns",
            &[("table", "String"), ("name", "String"), ("type", "String")],
            columns,
        )
        .await;
        // The tiles: every grained statement carries `AS bkt`; three buckets
        // more than the limit of 3 come back (the builder asked for 4).
        answer(
            server,
            "AS bkt",
            &[("day", "Date"), ("visitors", "UInt64")],
            vec![
                json!({"day": "2026-01-01", "visitors": "1"}),
                json!({"day": "2026-02-01", "visitors": "2"}),
                json!({"day": "2026-03-01", "visitors": "3"}),
                json!({"day": "2026-04-01", "visitors": "4"}),
            ],
        )
        .await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "meta": [], "data": [], "rows": 0 })),
            )
            .mount(server)
            .await;
    }

    async fn statements(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .collect()
    }

    async fn dashboard(server: &MockServer, requested: Option<Grain>, time: &TimeContext) -> Value {
        let ch = ChClient::new(server.uri(), "default".to_owned(), String::new());
        let obligations = PolicyEngineObligations::new(None, &ch);
        let q = DashboardQuery {
            board: Some("b1".to_owned()),
            year: None,
            filters: None,
            grain: requested.map(|g| g.as_str().to_owned()),
            params: None,
            fresh: None,
            only: None,
            strict_params: false,
        };
        let state = crate::state::AppState::without_a_database();
        get_body(
            &ch,
            &crate::routes::query::StatementGate::unrestricted(&state),
            &q,
            None,
            &[],
            &PlaceholderValues::none(),
            &obligations,
            (
                time,
                requested.into(),
                &lakehouse_bi::access::Viewer::system(),
                &tokio::sync::Semaphore::new(crate::tile_pool::TILES_PER_PROCESS),
            ),
        )
        .await
        .expect("the payload builds")
    }

    fn tile_statement(all: &[String], needle: &str) -> String {
        all.iter()
            .find(|s| s.contains("AS bkt") && s.contains(needle))
            .unwrap_or_else(|| panic!("no tile statement with {needle}: {all:#?}"))
            .clone()
    }

    #[tokio::test]
    async fn the_switch_regroups_every_truncated_chart_and_leaves_a_part_alone() {
        let server = MockServer::start().await;
        mount_board(&server, "").await;
        let body = dashboard(&server, Some(Grain::Quarter), &TimeContext::default()).await;
        let sent = statements(&server).await;
        // c_line (own: day) and c_month (own: month) follow the switch.
        let quarter = sent
            .iter()
            .filter(|s| s.contains("date_trunc('quarter', day)"))
            .count();
        assert_eq!(quarter, 2, "{sent:#?}");
        // c_dow (a part of the date) does not.
        let dow = tile_statement(&sent, "toDayOfWeek(day)");
        assert!(!dow.contains("date_trunc('quarter'"), "{dow}");
        assert_eq!(body["appliedGrain"], json!("quarter"));
        assert_eq!(body["grain"], json!(""));
        assert_eq!(body["reporting"]["timeZone"], json!("Asia/Jakarta"));
        assert_eq!(body["reporting"]["weekStart"], json!("monday"));
    }

    #[tokio::test]
    async fn without_a_switch_the_boards_saved_grain_applies_and_is_returned() {
        let server = MockServer::start().await;
        mount_board(&server, "year").await;
        let body = dashboard(&server, None, &TimeContext::default()).await;
        let sent = statements(&server).await;
        assert!(
            sent.iter().any(|s| s.contains("date_trunc('year', day)")),
            "{sent:#?}"
        );
        assert_eq!(body["grain"], json!("year"));
        assert_eq!(body["appliedGrain"], json!("year"));

        // The caller's own switch wins over the saved one.
        let body = dashboard(&server, Some(Grain::Month), &TimeContext::default()).await;
        assert_eq!(body["appliedGrain"], json!("month"));
    }

    /// The board of T4's `grainNotApplied` tests: a chart the switch changes
    /// (`c_line`), one that groups by a part of the date (`c_dow`), one whose
    /// dimension is not a date (`c_city`), one with no date grouping of its own
    /// (`c_plain`) and a KPI, whose type takes no date grouping (`c_kpi`).
    async fn mount_grain_switch_board(server: &MockServer) {
        mount_board_with(
            server,
            "",
            vec![
                chart_row("c_line", "day", "line", "day"),
                chart_row("c_dow", "day_of_week", "bar", "day"),
                chart_row_without_grain("c_city", "bar", "city"),
                chart_row_without_grain("c_plain", "bar", "day"),
                chart_row_without_grain("c_kpi", "kpi", ""),
            ],
            vec![
                json!({"table": "mart_a", "name": "day", "type": "Date"}),
                json!({"table": "mart_a", "name": "city", "type": "String"}),
                json!({"table": "mart_a", "name": "visitors", "type": "UInt32"}),
            ],
        )
        .await;
    }

    /// QA `LH-BI-9-05` (`BI-50`, plan D10, T4): while the dashboard's switch is
    /// on, every chart it does not change says why, in the four typed reasons.
    #[tokio::test]
    async fn while_the_switch_is_on_every_chart_it_does_not_change_says_why() {
        let server = MockServer::start().await;
        mount_grain_switch_board(&server).await;
        let body = dashboard(&server, Some(Grain::Month), &TimeContext::default()).await;
        let results = &body["results"];
        assert!(
            results["c_line"].get("grainNotApplied").is_none(),
            "the switch changed it: {results}"
        );
        assert_eq!(results["c_dow"]["grainNotApplied"], json!("part"));
        assert_eq!(results["c_city"]["grainNotApplied"], json!("not_a_date"));
        assert_eq!(results["c_plain"]["grainNotApplied"], json!("no_grain"));
        assert_eq!(results["c_kpi"]["grainNotApplied"], json!("kind"));
    }

    /// QA `LH-BI-9-05` (`BI-50`, plan D13): with no dashboard grain there is no
    /// control in play, so no tile carries the mark.
    #[tokio::test]
    async fn without_a_dashboard_grain_no_tile_carries_the_mark() {
        let server = MockServer::start().await;
        mount_grain_switch_board(&server).await;
        let body = dashboard(&server, None, &TimeContext::default()).await;
        for (id, tile) in body["results"]
            .as_object()
            .expect("the results are an object")
        {
            assert!(
                tile.get("grainNotApplied").is_none(),
                "{id} carries the mark without a grain: {tile}"
            );
        }
    }

    /// QA `LH-BI-9-05` (`BI-50`, plan D10): a chart that kept its own grain
    /// because the requested one does not fit its column keeps the older
    /// `grainSkipped` and is not marked twice.
    #[tokio::test]
    async fn a_chart_that_kept_its_grain_because_the_new_one_does_not_fit_carries_only_grain_skipped()
     {
        let server = MockServer::start().await;
        mount_board(&server, "").await;
        let body = dashboard(&server, Some(Grain::Hour), &TimeContext::default()).await;
        let line = &body["results"]["c_line"];
        assert_eq!(line["grainSkipped"], json!("hour"));
        assert!(line.get("grainNotApplied").is_none(), "{line}");
    }

    /// R5 (rule 14): a chart whose definition has a grain but which kept its
    /// stored statement — this read could not rebuild it — carries no mark:
    /// the switch never decided its grain, so "no date grouping of its own"
    /// would be a reason it did not find.
    #[tokio::test]
    async fn a_chart_that_kept_its_stored_statement_says_nothing_about_its_grain() {
        let server = MockServer::start().await;
        mount_board_with(
            &server,
            "",
            vec![json!({
                "id": "c_stored", "board": "b1", "created_by": "ui",
                "created_at": "2026-01-01 00:00:00",
                "spec_json": json!({
                    "spec": {
                        "id": "c_stored", "title": "c_stored", "kind": "line", "mart": "",
                        "sql": "SELECT day, visitors FROM serving.mart_a",
                        "x": "day", "y": "visitors",
                    },
                    "def": {
                        "title": "c_stored", "mart": "", "kind": "line",
                        "dimension": "day", "measures": ["visitors"], "limit": 3,
                        "order": "none", "grain": "day",
                    },
                    "hasYear": false,
                }).to_string(),
            })],
            vec![json!({"table": "mart_a", "name": "day", "type": "Date"})],
        )
        .await;
        let body = dashboard(&server, Some(Grain::Month), &TimeContext::default()).await;
        let tile = &body["results"]["c_stored"];
        assert!(
            tile.get("grainNotApplied").is_none(),
            "the chart kept its stored statement, so nothing calls its grain missing: {tile}"
        );
    }

    /// The one `target` parameter (`BI-52`, plan T5): a number with default 30
    /// and a maximum of 50. Mounted before [`mount_board`], which ends with a
    /// catch-all.
    async fn mount_target_param(server: &MockServer) {
        answer(
            server,
            "FROM console.bi_param FINAL",
            &[
                ("id", "String"),
                ("name", "String"),
                ("def_json", "String"),
                ("created_by", "String"),
                ("updated_at", "String"),
            ],
            vec![json!({
                "id": "p_target", "name": "target",
                "def_json": json!({
                    "name": "target", "label": "Target", "type": "number",
                    "default": 30, "min": 0, "max": 50,
                })
                .to_string(),
                "created_by": "ui", "updated_at": "2026-01-01 00:00:00",
            })],
        )
        .await;
    }

    /// [`dashboard`] with a request's `params` text and the strict flag
    /// (`BI-52`, plan T5), keeping the error so a test can see the 400.
    async fn dashboard_with_params(
        server: &MockServer,
        params: Option<&str>,
        strict_params: bool,
        time: &TimeContext,
    ) -> Result<Value, super::BodyError> {
        let ch = ChClient::new(server.uri(), "default".to_owned(), String::new());
        let obligations = PolicyEngineObligations::new(None, &ch);
        let q = DashboardQuery {
            board: Some("b1".to_owned()),
            year: None,
            filters: None,
            grain: None,
            params: params.map(str::to_owned),
            fresh: None,
            only: None,
            strict_params,
        };
        let state = crate::state::AppState::without_a_database();
        get_body(
            &ch,
            &crate::routes::query::StatementGate::unrestricted(&state),
            &q,
            None,
            &[],
            &PlaceholderValues::none(),
            &obligations,
            (
                time,
                GrainRequest::Saved,
                &lakehouse_bi::access::Viewer::system(),
                &tokio::sync::Semaphore::new(crate::tile_pool::TILES_PER_PROCESS),
            ),
        )
        .await
    }

    /// QA `LH-BI-11-05` (`BI-52`, plan D26, T5): a value that does not fit is
    /// listed for that parameter alone, the parameter takes the value in force
    /// and every tile is still read.
    #[tokio::test]
    async fn a_parameter_value_that_does_not_fit_is_listed_and_the_dashboard_is_still_read() {
        let server = MockServer::start().await;
        mount_target_param(&server).await;
        mount_board(&server, "").await;
        let body = dashboard_with_params(
            &server,
            Some(r#"{"target":51}"#),
            false,
            &TimeContext::default(),
        )
        .await
        .expect("a refused value no longer fails the page's read");
        let refused = body["refusedParams"]
            .as_array()
            .expect("refusedParams is a list");
        assert_eq!(refused.len(), 1, "{body}");
        assert_eq!(refused[0]["name"], json!("target"));
        let reason = refused[0]["reason"].as_str().expect("a sentence");
        assert!(reason.contains("at most 50"), "{reason}");
        assert!(
            !reason.contains("51"),
            "the value is not repeated: {reason}"
        );
        assert_eq!(
            body["appliedParams"]["target"].as_f64(),
            Some(30.0),
            "the default, the value in force: {body}"
        );
        assert!(
            body["results"]["c_line"].get("rows").is_some(),
            "the rest of the dashboard is drawn: {body}"
        );
    }

    /// QA `LH-BI-11-05` (`BI-52`, plan D25, T5): a name no definition has is
    /// ignored by the page's read and is not listed as a refusal.
    #[tokio::test]
    async fn a_name_that_is_not_a_parameter_is_ignored_by_the_dashboards_read() {
        let server = MockServer::start().await;
        mount_target_param(&server).await;
        mount_board(&server, "").await;
        let body = dashboard_with_params(
            &server,
            Some(r#"{"gone":1}"#),
            false,
            &TimeContext::default(),
        )
        .await
        .expect("an unknown name does not fail the page's read");
        assert_eq!(body["refusedParams"], json!([]));
    }

    /// QA `LH-BI-11-05` (`BI-52`, plan D23, T5): a read that makes a document
    /// still refuses the whole read, so the file cannot show another value.
    #[tokio::test]
    async fn a_read_that_makes_a_document_still_refuses_the_whole_read() {
        let server = MockServer::start().await;
        mount_target_param(&server).await;
        mount_board(&server, "").await;
        let ch = ChClient::new(server.uri(), "default".to_owned(), String::new());
        let obligations = PolicyEngineObligations::new(None, &ch);
        let q = DashboardQuery::for_render("b1", None, Some(r#"{"target":51}"#), None);
        let state = crate::state::AppState::without_a_database();
        let time = TimeContext::default();
        let got = get_body(
            &ch,
            &crate::routes::query::StatementGate::unrestricted(&state),
            &q,
            None,
            &[],
            &PlaceholderValues::none(),
            &obligations,
            (
                &time,
                GrainRequest::Saved,
                &lakehouse_bi::access::Viewer::system(),
                &tokio::sync::Semaphore::new(crate::tile_pool::TILES_PER_PROCESS),
            ),
        )
        .await;
        match got {
            Err(super::BodyError::Params(ApiError::BadRequest(message))) => {
                assert!(message.contains("at most 50"), "{message}");
            }
            other => panic!("expected the parameter 400, got {other:?}"),
        }
    }

    /// QA `LH-BI-11-06` (`BI-52`, plan D25, T5): `params` that is not a JSON
    /// object is still a 400 — the console never sends one.
    #[tokio::test]
    async fn params_that_are_not_an_object_are_still_a_bad_request() {
        let server = MockServer::start().await;
        mount_target_param(&server).await;
        mount_board(&server, "").await;
        let got = dashboard_with_params(&server, Some("[1]"), false, &TimeContext::default()).await;
        assert!(
            matches!(got, Err(super::BodyError::Params(_))),
            "expected the parameter 400"
        );
    }

    /// `BI-4` part B T5 (plan D8, `BI-4-AC1`): the second open is served from
    /// memory and says so, with the first open's `computedAt`; `fresh=1`
    /// computes again; the payload names the rule in force.
    #[tokio::test]
    async fn a_second_open_is_remembered_and_fresh_computes_again() {
        use crate::result_cache::{CacheScope, Fresh, ResultCache, scoped};
        let server = MockServer::start().await;
        mount_board(&server, "").await;
        let cache = std::sync::Arc::new(ResultCache::new(8));
        let time = TimeContext::default();
        let open = |fresh: Fresh| {
            scoped(
                CacheScope::new(
                    std::sync::Arc::clone(&cache),
                    lakehouse_bi::cache_rule::CacheRule::Follow,
                    fresh,
                ),
                dashboard(&server, None, &time),
            )
        };
        let first = open(Fresh::No).await;
        let second = open(Fresh::No).await;
        let forced = open(Fresh::parse(Some("1"))).await;
        let tiles: Vec<&String> = first["results"]
            .as_object()
            .unwrap()
            .iter()
            .filter(|(_, v)| v.get("computedAt").is_some())
            .map(|(id, _)| id)
            .collect();
        assert!(!tiles.is_empty(), "{first}");
        for id in tiles {
            assert_eq!(first["results"][id]["remembered"], json!(false), "{id}");
            assert_eq!(second["results"][id]["remembered"], json!(true), "{id}");
            assert_eq!(
                second["results"][id]["computedAt"], first["results"][id]["computedAt"],
                "{id}"
            );
            assert_eq!(forced["results"][id]["remembered"], json!(false), "{id}");
        }
        assert_eq!(first["cacheRule"], json!({ "mode": "default" }));
    }

    #[tokio::test]
    async fn own_sets_the_saved_grain_aside_for_this_view() {
        let server = MockServer::start().await;
        mount_board(&server, "year").await;
        let ch = ChClient::new(server.uri(), "default".to_owned(), String::new());
        let obligations = PolicyEngineObligations::new(None, &ch);
        let q = DashboardQuery {
            board: Some("b1".to_owned()),
            year: None,
            filters: None,
            grain: Some("own".to_owned()),
            params: None,
            fresh: None,
            only: None,
            strict_params: false,
        };
        let state = crate::state::AppState::without_a_database();
        let body = get_body(
            &ch,
            &crate::routes::query::StatementGate::unrestricted(&state),
            &q,
            None,
            &[],
            &PlaceholderValues::none(),
            &obligations,
            (
                &TimeContext::default(),
                super::GrainRequest::Own,
                &lakehouse_bi::access::Viewer::system(),
                &tokio::sync::Semaphore::new(crate::tile_pool::TILES_PER_PROCESS),
            ),
        )
        .await
        .unwrap();
        assert_eq!(
            body["grain"],
            json!("year"),
            "the saved default is still reported"
        );
        assert_eq!(body["appliedGrain"], Value::Null);
        let sent = statements(&server).await;
        assert!(
            sent.iter().all(|s| !s.contains("date_trunc('year'")),
            "{sent:#?}"
        );
        assert_eq!(
            super::parse_grain_request(Some("own")).unwrap(),
            GrainRequest::Own
        );
        assert_eq!(
            super::parse_grain_request(None).unwrap(),
            GrainRequest::Saved
        );
        assert!(super::parse_grain_request(Some("hour_of_day")).is_err());
    }

    #[tokio::test]
    async fn every_grained_tile_reports_the_grain_it_was_cut_with_and_its_columns_kind() {
        let server = MockServer::start().await;
        mount_board(&server, "").await;
        let body = dashboard(&server, Some(Grain::Quarter), &TimeContext::default()).await;
        assert_eq!(body["results"]["c_line"]["grain"], json!("quarter"));
        assert_eq!(body["results"]["c_line"]["grainColumn"], json!("date"));
        assert_eq!(body["results"]["c_dow"]["grain"], json!("day_of_week"));
    }

    #[tokio::test]
    async fn a_chart_that_cannot_take_the_switch_keeps_its_own_and_says_so() {
        let server = MockServer::start().await;
        mount_board(&server, "").await;
        // `hour` on a plain date.
        let body = dashboard(&server, Some(Grain::Hour), &TimeContext::default()).await;
        assert_eq!(body["results"]["c_line"]["grainSkipped"], json!("hour"));
        assert_eq!(body["results"]["c_month"]["grainSkipped"], json!("hour"));
        assert!(
            body["results"]["c_dow"].get("grainSkipped").is_none(),
            "a part is not offered the switch, so it has nothing to skip"
        );
    }

    #[tokio::test]
    async fn a_result_longer_than_the_limit_keeps_the_latest_buckets_and_is_marked() {
        let server = MockServer::start().await;
        mount_board(&server, "").await;
        let body = dashboard(&server, None, &TimeContext::default()).await;
        let tile = &body["results"]["c_month"];
        assert_eq!(tile["truncated"], json!(true), "{tile}");
        assert_eq!(tile["truncatedLimit"], json!(3), "{tile}");
        let days: Vec<&str> = tile["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["day"].as_str().unwrap())
            .collect();
        assert_eq!(days, ["2026-02-01", "2026-03-01", "2026-04-01"]);
    }

    #[tokio::test]
    async fn the_report_zone_and_week_start_reach_the_statements() {
        let server = MockServer::start().await;
        mount_board(&server, "week").await;
        let time = TimeContext::new("Europe/Berlin", WeekStart::Sunday).unwrap();
        dashboard(&server, None, &time).await;
        let sent = statements(&server).await;
        assert!(
            sent.iter()
                .any(|s| s.contains("date_trunc('week', day + toIntervalDay(1))")),
            "{sent:#?}"
        );
    }

    #[test]
    fn the_grain_query_value_must_be_a_truncation() {
        assert_eq!(parse_grain_param(None).unwrap(), None);
        assert_eq!(parse_grain_param(Some(" ")).unwrap(), None);
        assert_eq!(
            parse_grain_param(Some("month")).unwrap(),
            Some(Grain::Month)
        );
        for bad in ["fortnight", "day_of_week", "Month", "month;--"] {
            assert!(
                matches!(parse_grain_param(Some(bad)), Err(ApiError::BadRequest(_))),
                "{bad}"
            );
        }
    }

    async fn records(
        server: &MockServer,
        q: RecordsQuery,
        time: &TimeContext,
    ) -> Result<Value, ApiError> {
        let ch = ChClient::new(server.uri(), "default".to_owned(), String::new());
        let obligations = PolicyEngineObligations::new(None, &ch);
        let state = crate::state::AppState::without_a_database();
        records_for_roles(
            &ch,
            q,
            (&[], &lakehouse_bi::access::Viewer::system()),
            &PlaceholderValues::none(),
            &obligations,
            time,
            &crate::routes::query::StatementGate::unrestricted(&state),
        )
        .await
    }

    fn bucket_query(column: &str, value: &str, grain: &str) -> RecordsQuery {
        RecordsQuery {
            mart: Some("mart_a".to_owned()),
            column: Some(column.to_owned()),
            value: Some(value.to_owned()),
            grain: Some(grain.to_owned()),
            ..RecordsQuery::default()
        }
    }

    async fn mount_records(server: &MockServer) {
        answer(
            server,
            "FROM system.columns",
            &[("name", "String"), ("type", "String")],
            vec![
                json!({"name": "day", "type": "Date"}),
                json!({"name": "seen_at", "type": "DateTime"}),
                json!({"name": "place", "type": "String"}),
            ],
        )
        .await;
        answer(
            server,
            "count()",
            &[("n", "UInt64")],
            vec![json!({"n": "2"})],
        )
        .await;
        answer(
            server,
            "ORDER BY ALL",
            &[("day", "Date")],
            vec![json!({"day": "2026-03-04"}), json!({"day": "2026-03-20"})],
        )
        .await;
    }

    #[tokio::test]
    async fn records_for_a_clicked_month_are_selected_by_the_bucket_in_the_report_zone() {
        let server = MockServer::start().await;
        mount_records(&server).await;
        let time = TimeContext::new("Europe/Berlin", WeekStart::Monday).unwrap();
        let body = records(
            &server,
            bucket_query("seen_at", "2026-03-01", "month"),
            &time,
        )
        .await
        .unwrap();
        assert_eq!(body["total"], json!(2));
        let sent = statements(&server).await;
        let rows = sent.iter().find(|s| s.contains("ORDER BY ALL")).unwrap();
        assert!(
            rows.contains(
                "toString(date_trunc('month', toTimeZone(seen_at, 'Europe/Berlin'))) = '2026-03-01'"
            ),
            "{rows}"
        );
        let count = sent.iter().find(|s| s.contains("count()")).unwrap();
        assert!(
            count.contains("date_trunc('month'"),
            "the total counts the same bucket: {count}"
        );
    }

    #[tokio::test]
    async fn a_bucket_on_a_column_that_is_not_a_date_or_without_a_value_is_refused() {
        let server = MockServer::start().await;
        mount_records(&server).await;
        let t = TimeContext::default();
        let err = records(&server, bucket_query("place", "x", "month"), &t)
            .await
            .unwrap_err();
        assert!(matches!(err, ApiError::BadRequest(_)), "{err:?}");
        let err = records(&server, bucket_query("day", "x", "hour"), &t)
            .await
            .unwrap_err();
        assert!(
            matches!(err, ApiError::BadRequest(_)),
            "a plain date has no hour: {err:?}"
        );
        let err = records(&server, bucket_query("day", "x", "day_of_week"), &t)
            .await
            .unwrap_err();
        assert!(
            matches!(err, ApiError::BadRequest(_)),
            "a part has no records: {err:?}"
        );
        let q = RecordsQuery {
            mart: Some("mart_a".to_owned()),
            grain: Some("month".to_owned()),
            ..RecordsQuery::default()
        };
        let err = records(&server, q, &t).await.unwrap_err();
        assert!(matches!(err, ApiError::BadRequest(_)), "{err:?}");
    }
}

#[cfg(test)]
mod table_tiles {
    //! `BI-16` part A on the dashboard payload: a raw table's first page with
    //! its total, a pivot cut at the cell cap, and a KPI that compares. A
    //! wiremock `ClickHouse` answers the store reads and records every
    //! statement it is sent.

    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use lakehouse_bi::grain::TimeContext;
    use lakehouse_clickhouse::ChClient;
    use serde_json::{Value, json};
    use wiremock::matchers::{body_string_contains, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::{DashboardQuery, GrainRequest, get_body};
    use crate::policy_engine::PolicyEngineObligations;
    use crate::sql_rewrite::PlaceholderValues;

    async fn answer(
        server: &MockServer,
        statement_has: &str,
        meta: &[(&str, &str)],
        data: Vec<Value>,
    ) {
        let meta: Vec<Value> = meta
            .iter()
            .map(|(n, t)| json!({ "name": n, "type": t }))
            .collect();
        let rows = data.len();
        Mock::given(method("POST"))
            .and(body_string_contains(statement_has))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "meta": meta, "data": data, "rows": rows })),
            )
            .mount(server)
            .await;
    }

    fn chart_row(id: &str, kind: &str, def: &Value) -> Value {
        let spec = json!({
            "id": id, "title": id, "kind": kind, "mart": "mart_a",
            "sql": "SELECT stored", "x": "", "y": "visitors"
        });
        let mut def = def.clone();
        def["title"] = json!(id);
        def["mart"] = json!("mart_a");
        def["kind"] = json!(kind);
        json!({
            "id": id, "board": "b1", "created_by": "ui", "created_at": "2026-01-01 00:00:00",
            "spec_json": json!({ "spec": spec, "def": def, "hasYear": false }).to_string(),
        })
    }

    /// Board `b1` with a raw table, a five-value pivot and a KPI that compares
    /// with its previous month, all on `mart_a`.
    async fn mount_board(server: &MockServer, pivot_rows: usize) {
        let values: Vec<Value> = ["sum", "avg", "min", "max", "count"]
            .iter()
            .map(|a| json!({ "column": "visitors", "aggregate": a }))
            .collect();
        let charts = vec![
            chart_row(
                "c_rows",
                "table",
                &json!({ "tableMode": "rows", "columns": ["place", "visitors"] }),
            ),
            chart_row(
                "c_pivot",
                "pivot",
                &json!({ "rows": ["place"], "values": values }),
            ),
            chart_row(
                "c_kpi",
                "kpi",
                &json!({
                    "measures": ["visitors"], "aggregate": "sum",
                    "compare": { "kind": "previous", "dateColumn": "day", "period": "month" },
                }),
            ),
        ];
        let meta = [
            ("id", "String"),
            ("board", "String"),
            ("created_by", "String"),
            ("created_at", "String"),
            ("spec_json", "String"),
        ];
        answer(server, "FROM console.bi_chart FINAL", &meta, charts).await;
        answer(
            server,
            "FROM console.bi_board FINAL",
            &[("id", "String")],
            vec![json!({
                "id": "b1", "name": "B", "description": "", "created_by": "", "layout_json": "{}",
                "filters_json": "[]", "public_token": "", "embed_enabled": 0, "folder_id": "",
                "embed_revoked_before": "0", "embed_revoked_jti_json": "[]",
                "embed_origins_json": "[]", "refresh_seconds": 0, "grain": "",
                "created_at": "2026-01-01 00:00:00",
            })],
        )
        .await;
        answer(
            server,
            "SELECT table, name, type FROM system.columns",
            &[("table", "String"), ("name", "String"), ("type", "String")],
            vec![
                json!({"table": "mart_a", "name": "day", "type": "Date"}),
                json!({"table": "mart_a", "name": "place", "type": "String"}),
                json!({"table": "mart_a", "name": "visitors", "type": "UInt32"}),
            ],
        )
        .await;
        answer(
            server,
            "count() AS n FROM",
            &[("n", "UInt64")],
            vec![json!({ "n": "237" })],
        )
        .await;
        answer(
            server,
            "GROUPING SETS",
            &[("place", "String"), ("__v0", "UInt64")],
            (0..pivot_rows)
                .map(|i| json!({ "place": format!("p{i}"), "__v0": "1" }))
                .collect(),
        )
        .await;
        answer(
            server,
            "ORDER BY day DESC LIMIT 12",
            &[("day", "Date"), ("v", "UInt64")],
            vec![
                json!({"day": "2026-02-01", "v": "5"}),
                json!({"day": "2026-03-01", "v": "7"}),
            ],
        )
        .await;
        answer(
            server,
            "LIMIT 50 OFFSET 0",
            &[("place", "String"), ("visitors", "UInt32")],
            vec![json!({ "place": "a", "visitors": 1 })],
        )
        .await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "meta": [], "data": [], "rows": 0 })),
            )
            .mount(server)
            .await;
    }

    async fn dashboard(server: &MockServer) -> Value {
        let ch = ChClient::new(server.uri(), "default".to_owned(), String::new());
        let obligations = PolicyEngineObligations::new(None, &ch);
        let q = DashboardQuery {
            board: Some("b1".to_owned()),
            year: None,
            filters: None,
            grain: None,
            params: None,
            fresh: None,
            only: None,
            strict_params: false,
        };
        let state = crate::state::AppState::without_a_database();
        get_body(
            &ch,
            &crate::routes::query::StatementGate::unrestricted(&state),
            &q,
            None,
            &[],
            &PlaceholderValues::none(),
            &obligations,
            (
                &TimeContext::default(),
                GrainRequest::Saved,
                &lakehouse_bi::access::Viewer::system(),
                &tokio::sync::Semaphore::new(crate::tile_pool::TILES_PER_PROCESS),
            ),
        )
        .await
        .expect("the payload builds")
    }

    async fn statements(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .collect()
    }

    #[tokio::test]
    async fn a_raw_tables_tile_carries_its_first_page_and_the_total_of_the_rows_behind_it() {
        let server = MockServer::start().await;
        mount_board(&server, 3).await;
        let body = dashboard(&server).await;
        let tile = &body["results"]["c_rows"];
        assert_eq!(tile["total"], json!(237));
        assert_eq!(tile["limit"], json!(50));
        assert_eq!(tile["offset"], json!(0));
        assert_eq!(tile["rows"].as_array().unwrap().len(), 1);
        let sent = statements(&server).await;
        assert!(
            sent.iter().any(|s| s.contains(
                "SELECT place, visitors FROM serving.mart_a ORDER BY place, visitors LIMIT 50 OFFSET 0"
            )),
            "{sent:#?}"
        );
        assert!(
            sent.iter()
                .any(|s| s.contains("SELECT count() AS n FROM serving.mart_a")),
            "{sent:#?}"
        );
        assert_eq!(body["charts"][0]["def"]["tableMode"], json!("rows"));
    }

    #[tokio::test]
    async fn a_pivot_is_cut_at_its_cell_cap_and_says_so_only_when_it_was() {
        // Five values: 10 000 cells / 5 = 2 000 long-format rows.
        let server = MockServer::start().await;
        mount_board(&server, 2001).await;
        let body = dashboard(&server).await;
        let tile = &body["results"]["c_pivot"];
        assert_eq!(tile["rows"].as_array().unwrap().len(), 2000);
        assert_eq!(tile["truncated"], json!(true));

        let server = MockServer::start().await;
        mount_board(&server, 2000).await;
        let body = dashboard(&server).await;
        let tile = &body["results"]["c_pivot"];
        assert_eq!(tile["rows"].as_array().unwrap().len(), 2000);
        assert!(tile.get("truncated").is_none(), "{tile}");
    }

    #[tokio::test]
    async fn a_kpi_that_compares_returns_its_periods_and_the_grain_that_labels_them() {
        let server = MockServer::start().await;
        mount_board(&server, 3).await;
        let body = dashboard(&server).await;
        let tile = &body["results"]["c_kpi"];
        assert_eq!(tile["grain"], json!("month"));
        assert_eq!(tile["rows"].as_array().unwrap().len(), 2);
        assert_eq!(tile["rows"][1]["v"], json!("7"));
    }
}

#[cfg(test)]
mod sec58_mart_name_gate {
    //! SEC-58: the shared `serving` catalog's table and column names must not
    //! be listed to a tenant that does not own it. The gate is
    //! `catalog::catalog_tenant_refusal` (SEC-20/SEC-50), already the one
    //! catalog and pipelines use. These tests use the same two-harness shape
    //! as `catalog::tenant_scoping`: a real seeded Postgres for the tenant
    //! count and a wiremock `ClickHouse` for the `system.tables`/`system.columns`
    //! reads that must never happen for an outsider.

    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use axum::Extension;
    use axum::extract::{Query, State};
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::Response;
    use lakehouse_auth::{PermissionSet, Principal, PrincipalId};
    use lakehouse_store::PgPool;
    // Force-links the `#[ctor]` Postgres testcontainer bootstrap.
    use lakehouse_test_support as _;
    use uuid::Uuid;
    use wiremock::matchers::{body_string_contains, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::{FieldsQuery, JoinSuggestionsQuery, fields, join_suggestions};
    use crate::config::Config;
    use crate::state::AppState;

    const TENANT_A: &str = "11111111-1111-4111-8111-000000000001";
    const TENANT_B: &str = "11111111-1111-4111-8111-000000000002";

    fn state_for(pool: &PgPool, ch_url: &str, catalog_tenant_id: Option<&str>) -> AppState {
        let options = pool.connect_options();
        let mut env = std::collections::HashMap::new();
        env.insert(
            "DATABASE_URL".to_owned(),
            format!(
                "postgres://{}:postgres@{}:{}/{}",
                options.get_username(),
                options.get_host(),
                options.get_port(),
                options.get_database().expect("a named test database"),
            ),
        );
        env.insert("CH_URL".to_owned(), ch_url.to_owned());
        if let Some(id) = catalog_tenant_id {
            env.insert("CATALOG_TENANT_ID".to_owned(), id.to_owned());
        }
        AppState::new(Config::from_map(&env).expect("a valid test Config"))
    }

    fn principal(tenant_ids: &[Uuid], permissions: &str) -> Principal {
        Principal {
            id: PrincipalId::User(Uuid::new_v4()),
            tenant_ids: tenant_ids.to_vec(),
            display_name: "Test Principal".to_owned(),
            permissions: PermissionSet::parse(permissions),
            provider: "session".to_owned(),
            must_change_password: false,
            role_names: Vec::new(),
        }
    }

    /// A `ClickHouse` that reports two `serving` marts and their columns, and
    /// answers every other read (calculated fields, BI table setup) with an
    /// empty but well-formed result.
    async fn mock_serving_catalog() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_string_contains("FROM system.tables"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "meta": [
                    {"name": "name", "type": "String"},
                    {"name": "total_rows", "type": "String"},
                ],
                "data": [
                    {"name": "sales", "total_rows": "42"},
                    {"name": "stock", "total_rows": "7"},
                ],
                "rows": 2,
            })))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_string_contains("FROM system.columns"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "meta": [
                    {"name": "name", "type": "String"},
                    {"name": "type", "type": "String"},
                    {"name": "position", "type": "UInt64"},
                    {"name": "table", "type": "String"},
                    {"name": "key", "type": "String"},
                ],
                "data": [
                    {"name": "amount", "type": "UInt64", "position": "1", "table": "sales", "key": "0"},
                    {"name": "region", "type": "String", "position": "2", "table": "sales", "key": "0"},
                    {"name": "qty", "type": "UInt64", "position": "1", "table": "stock", "key": "0"},
                ],
                "rows": 3,
            })))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "meta": [], "data": [], "rows": 0,
            })))
            .with_priority(10)
            .mount(&server)
            .await;
        server
    }

    async fn json_of(resp: Response) -> (StatusCode, serde_json::Value) {
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    async fn no_metadata_was_read(server: &MockServer) {
        let queries: Vec<String> = server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .collect();
        assert!(
            !queries.iter().any(|q| q.contains("system.tables")),
            "an outsider must not read system.tables: {queries:?}"
        );
        assert!(
            !queries.iter().any(|q| q.contains("system.columns")),
            "an outsider must not read system.columns: {queries:?}"
        );
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn an_outsider_tenant_gets_an_empty_mart_list_and_no_metadata_query(pool: PgPool) {
        let ch = mock_serving_catalog().await;
        let state = state_for(&pool, &ch.uri(), Some(TENANT_A));
        let outsider = principal(&[TENANT_B.parse().unwrap()], "dashboard:read");

        let (status, body) = json_of(
            fields(
                State(state),
                Extension(outsider),
                HeaderMap::new(),
                Query(FieldsQuery {
                    mart: None,
                    source: None,
                    joins: None,
                }),
            )
            .await,
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, serde_json::json!({ "marts": [] }));
        no_metadata_was_read(&ch).await;
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn an_outsider_naming_a_mart_or_joins_gets_the_hidden_mart_404(pool: PgPool) {
        let ch = mock_serving_catalog().await;
        let state = state_for(&pool, &ch.uri(), Some(TENANT_A));

        for query in [
            FieldsQuery {
                mart: Some("sales".to_owned()),
                source: None,
                joins: None,
            },
            FieldsQuery {
                mart: Some("sales".to_owned()),
                source: None,
                joins: Some(
                    r#"[{"mart":"stock","type":"left","on":[{"left":"amount","op":"=","right":"qty"}]}]"#
                        .to_owned(),
                ),
            },
        ] {
            let (status, body) = json_of(
                fields(
                    State(state.clone()),
                    Extension(principal(&[TENANT_B.parse().unwrap()], "dashboard:read")),
                    HeaderMap::new(),
                    Query(query),
                )
                .await,
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
            assert!(
                !body.to_string().contains("amount"),
                "no column name may leak: {body}"
            );
            assert!(
                !body.to_string().contains("qty"),
                "no joined column name may leak: {body}"
            );
        }
        no_metadata_was_read(&ch).await;
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn a_forged_x_tenant_header_is_refused_before_any_metadata_query(pool: PgPool) {
        let ch = mock_serving_catalog().await;
        let state = state_for(&pool, &ch.uri(), Some(TENANT_A));
        let mut headers = HeaderMap::new();
        headers.insert("x-tenant", TENANT_B.parse().unwrap());

        let (status, _) = json_of(
            fields(
                State(state),
                Extension(principal(&[TENANT_A.parse().unwrap()], "dashboard:read")),
                headers,
                Query(FieldsQuery {
                    mart: None,
                    source: None,
                    joins: None,
                }),
            )
            .await,
        )
        .await;

        assert_eq!(status, StatusCode::NOT_FOUND);
        no_metadata_was_read(&ch).await;
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn a_catalog_tenant_member_and_an_admin_still_see_marts_and_columns(pool: PgPool) {
        let ch = mock_serving_catalog().await;
        let state = state_for(&pool, &ch.uri(), Some(TENANT_A));
        let callers = [
            principal(&[TENANT_A.parse().unwrap()], "dashboard:read"),
            principal(&[], "*:*"),
        ];
        for caller in callers {
            let (status, body) = json_of(
                fields(
                    State(state.clone()),
                    Extension(caller.clone()),
                    HeaderMap::new(),
                    Query(FieldsQuery {
                        mart: None,
                        source: None,
                        joins: None,
                    }),
                )
                .await,
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let names: Vec<&str> = body["marts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["name"].as_str().unwrap())
                .collect();
            assert_eq!(names, vec!["sales", "stock"]);

            let (status, body) = json_of(
                fields(
                    State(state.clone()),
                    Extension(caller.clone()),
                    HeaderMap::new(),
                    Query(FieldsQuery {
                        mart: Some("sales".to_owned()),
                        source: None,
                        joins: None,
                    }),
                )
                .await,
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert!(
                body["columns"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|c| c["name"] == "amount")
            );
        }
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn an_outsider_gets_no_join_suggestions_but_a_catalog_member_does(pool: PgPool) {
        let ch = mock_serving_catalog().await;
        let state = state_for(&pool, &ch.uri(), Some(TENANT_A));
        let query = || {
            Query(JoinSuggestionsQuery {
                left: Some("sales".to_owned()),
                right: Some("stock".to_owned()),
            })
        };

        let (status, body) = json_of(
            join_suggestions(
                State(state.clone()),
                Extension(principal(&[TENANT_B.parse().unwrap()], "dashboard:read")),
                HeaderMap::new(),
                query(),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        let (status, body) = json_of(
            join_suggestions(
                State(state),
                Extension(principal(&[TENANT_A.parse().unwrap()], "dashboard:read")),
                HeaderMap::new(),
                query(),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body["pairs"].is_array());
    }
}

// QA `LH-DATA-1-03` (`DATA-70`): the mart list used to be every table in
// `serving`, Views included, so the publish overview listed a view as a
// mart with 0 rows and offered to publish it. The regression this guards:
// dropping the engine filter puts the view back in the list.
#[cfg(test)]
mod mart_list_views {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use lakehouse_clickhouse::ChClient;
    use serde_json::{Value, json};
    use wiremock::matchers::{body_string_contains, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::fields_body;

    /// What `ClickHouse` answers for a mart list: `name` and `total_rows` as
    /// strings, exactly the shape [`fields_body`] parses.
    fn marts_body(names: &[&str]) -> Value {
        json!({
            "meta": [
                {"name": "name", "type": "String"},
                {"name": "total_rows", "type": "String"},
            ],
            "data": names
                .iter()
                .map(|name| json!({"name": name, "total_rows": "7"}))
                .collect::<Vec<_>>(),
            "rows": names.len(),
        })
    }

    #[tokio::test]
    async fn the_mart_list_leaves_views_out_and_keeps_a_materialized_view() {
        let server = MockServer::start().await;
        // The view-excluding statement is answered with what `ClickHouse`
        // would return for it. Anything else — the pre-fix statement, which
        // carried no engine filter — gets the `View` row too, so a regression
        // fails the assertion below instead of hiding in the mock.
        Mock::given(method("POST"))
            .and(body_string_contains("FROM system.tables"))
            .and(body_string_contains("engine != 'View'"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(marts_body(&["mart_atlas", "mart_mv"])),
            )
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_string_contains("FROM system.tables"))
            .respond_with(ResponseTemplate::new(200).set_body_json(marts_body(&[
                "mart_atlas",
                "mart_mv",
                "replication_slot_health",
            ])))
            .with_priority(10)
            .mount(&server)
            .await;

        let ch = ChClient::new(server.uri(), "default".to_owned(), String::new());
        let body = fields_body(&ch, None).await.expect("the mart list answers");

        let names: Vec<&str> = body["marts"]
            .as_array()
            .expect("marts is an array")
            .iter()
            .filter_map(|mart| mart["name"].as_str())
            .collect();
        // `replication_slot_health` is a `View` (the Dagster replication view);
        // `mart_mv` is a `MaterializedView`, which the catalog lists as a mart.
        assert_eq!(names, ["mart_atlas", "mart_mv"]);
    }
}

// BI-6: the role rewrite on the statement shapes of the chart builder. A test-only
// module of its own file; declared here, last, because `routes/mod.rs` may have no
// non-test item after a `#[cfg(test)]` module (`tests/sec11_guard.rs`).
#[cfg(test)]
#[path = "chart_shapes_rewrite.rs"]
mod chart_shapes_rewrite;

// BI-7: the role rewrite on charts that join tables; see `chart_shapes_rewrite` above.
#[cfg(test)]
#[path = "join_rewrite.rs"]
mod join_rewrite;

// BI-10: the role rewrite on charts that bin a number or draw a grid; see
// `chart_shapes_rewrite` above.
#[cfg(test)]
#[path = "bin_rewrite.rs"]
mod bin_rewrite;

// BI-16 part B: the role rewrite on the progress, histogram and bullet
// statements; reuses the governed table and helpers of `bin_rewrite` above.
#[cfg(test)]
#[path = "type_b_rewrite.rs"]
mod type_b_rewrite;

// BI-11: the role rewrite on the three ways a parameter's value reaches a
// statement; see `chart_shapes_rewrite` above.
#[cfg(test)]
#[path = "param_rewrite.rs"]
mod param_rewrite;

// BI-18 part C: tabs, tab ties and section tiles on the dashboard routes; see
// `chart_shapes_rewrite` above. It uses the helpers of `typed_filters`.
#[cfg(test)]
#[path = "layout_tabs.rs"]
mod layout_tabs;

// BI-18 part C, part 2: what every read and write path does about the trash and
// the personal space; the ignored tests check the clauses on the real engine.
#[path = "organise_paths.rs"]
mod organise_paths;
