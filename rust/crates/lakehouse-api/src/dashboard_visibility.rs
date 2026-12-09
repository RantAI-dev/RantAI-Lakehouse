//! GOV-17: one API-owned resolver for "does the caller's CURRENT table grants
//! let them see this whole dashboard?".
//!
//! # The invariant
//!
//! A person restricted to some tables must not see a dashboard that depends on
//! any other table. Hiding only the tile's values while leaving its title,
//! chart labels, counts or error text visible does not meet that requirement.
//! So the resolver returns the set of board ids whose data dependency is not
//! readable, and the built-in board's own visibility, and the API narrows the
//! request's [`Viewer`] with them BEFORE any tile query is dispatched. The
//! store's existing ACL, personal-space and tenant predicates still decide
//! what is otherwise visible: this overlay only ever removes.
//!
//! # How dependencies are decided
//!
//! Dependencies come from metadata only — no chart data SQL is executed. The
//! stored chart's final SQL is parsed with the SAME
//! [`crate::sql_rewrite::referenced_tables`] the policy engine uses (no second
//! regex parser), and its structured definition (mart, SQL source, joins,
//! secondary/combined layers, SQL sources of those layers) is read as well so
//! a stale or missing final-SQL field cannot drop a dependency. SQL sources are
//! read in one batched metadata query. The built-in "Main" tiles from
//! `BUILTIN_DASHBOARD_SPEC` are parsed the same way.
//!
//! # Failing closed
//!
//! An unparseable statement, a missing SQL source, a store outage or an
//! oversized deny-list never widen access: the board is hidden or the request
//! fails with a classified error. There is no fallback to `Viewer::system`,
//! no empty-dependency shortcut and no cache that survives a grant change —
//! grants are read from Postgres on every request.

use std::collections::{HashMap, HashSet};

use axum::http::HeaderMap;
use lakehouse_auth::Principal;
use lakehouse_bi::access::{MAX_SCOPE_IDS, TooManyIds, Viewer};
use lakehouse_bi::sources::{self, SqlSource};
use lakehouse_bi::specs::ChartKind;
use lakehouse_bi::store::{self, ChartInput, StoredChartSpec};
use sqlparser::dialect::ClickHouseDialect;

use crate::policy_engine::{PolicyEngineError, PolicyEngineObligations};
use crate::sql_rewrite::{ObligationsSource, SystemTablesCatalog, TableKeys};
use crate::state::AppState;
use crate::table_access::{self, TableAccess};
use crate::upstream_error;
use lakehouse_core::ApiError;

/// The table-dependent part of a caller's dashboard visibility. Empty lists
/// and `builtin_visible = true` mean "no narrowing" (the unrestricted case).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TableVisibility {
    /// Board ids whose required data dependency is unreadable.
    pub(crate) hidden_boards: Vec<String>,
    /// Whether the built-in "Main" board's dependencies are all readable.
    pub(crate) builtin_visible: bool,
    /// GOV-17 review R2: saved SQL source ids whose statement reads a table
    /// this caller may not read (or that cannot be resolved). Empty for an
    /// unrestricted caller. A source is a standalone resource too: its SQL and
    /// columns must not be listable merely because its folder is visible.
    pub(crate) hidden_sources: Vec<String>,
}

impl TableVisibility {
    pub(crate) fn unrestricted() -> Self {
        Self {
            hidden_boards: Vec::new(),
            builtin_visible: true,
            hidden_sources: Vec::new(),
        }
    }

    /// Whether `board_id` is hidden by this table-visibility overlay (`SEC-88`).
    pub(crate) fn hides_board(&self, board_id: &str) -> bool {
        if board_id.trim().is_empty() || board_id == store::DEFAULT_BOARD_ID {
            !self.builtin_visible
        } else {
            self.hidden_boards.iter().any(|id| id == board_id)
        }
    }
}

/// Resolve the caller's effective visibility from a FRESH read of their table
/// grants and a batched metadata read of boards, charts and SQL sources.
///
/// # Errors
///
/// A classified store error (never upstream text) when the grants, charts or
/// sources cannot be read, or `Unavailable` with the fixed `TooManyIds`
/// sentence when the deny-list would exceed [`MAX_SCOPE_IDS`]. Either outcome
/// hides the dashboard; neither widens access.
pub(crate) async fn resolve_visibility(
    state: &AppState,
    principal: &Principal,
) -> Result<TableVisibility, ApiError> {
    resolve_visibility_for_roles(state, &principal.role_names).await
}

/// [`resolve_visibility`] for a read whose effective identity is a fixed set of
/// role names rather than a signed-in principal — a signed embed reads as the
/// `Dashboard Viewer` role (`embed::EMBED_VIEWER_ROLE`). No new, unrestricted
/// principal is invented here.
///
/// # Errors
///
/// As [`resolve_visibility`].
pub(crate) async fn resolve_visibility_for_roles(
    state: &AppState,
    roles: &[String],
) -> Result<TableVisibility, ApiError> {
    resolve_visibility_for_role_sets(state, &[roles.to_vec()]).await
}

/// [`resolve_visibility`] over the intersection of several role sets (`SEC-88`,
/// `LH-GOV-6-02`): a board or saved SQL source is hidden whenever ANY role set
/// in `role_sets` cannot read one of its table dependencies.
///
/// Used by public dashboard links, which must satisfy both the publisher's
/// live roles AND `Dashboard Viewer` independently (flattening both into one
/// role list would union their table grants).
///
/// # Errors
///
/// As [`resolve_visibility`].
pub(crate) async fn resolve_visibility_for_role_sets(
    state: &AppState,
    role_sets: &[Vec<String>],
) -> Result<TableVisibility, ApiError> {
    let mut narrowed: Vec<TableAccess> = Vec::new();
    for roles in role_sets {
        let access = table_access::for_roles(state.pg.as_deref(), roles)
            .await
            .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;
        if !access.is_all() {
            narrowed.push(access);
        }
    }
    // The common, unrestricted case pays no `ClickHouse` metadata read at all.
    // A genuine `*:*`/`All`/no-role principal keeps established access.
    if narrowed.is_empty() {
        return Ok(TableVisibility::unrestricted());
    }

    // GOV-17: `system()` reads META-DATA only — chart/source rows are used to
    // collect dependency keys, never returned to a caller and never executed
    // as chart data SQL. No request handler sees these unfiltered rows.
    let system = Viewer::system();
    let (stored, sources) = tokio::try_join!(
        store::list_stored_charts(&state.clickhouse, &system),
        sources::list_sources(&state.clickhouse),
    )
    .map_err(|err| upstream_error::ch_error(&upstream_error::DATABASE, &err))?;
    let sources: HashMap<String, SqlSource> = sources
        .into_iter()
        .map(|source| (source.id.clone(), source))
        .collect();

    let mut hidden: Vec<String> = Vec::new();
    let mut builtin_visible = true;

    for chart in &stored {
        let Ok(keys) = stored_chart_tables(chart, &sources) else {
            hide_board(&mut hidden, &mut builtin_visible, &chart.board);
            continue;
        };
        if !narrowed.iter().all(|access| tables_allowed(access, &keys)) {
            hide_board(&mut hidden, &mut builtin_visible, &chart.board);
        }
    }

    for kpi in lakehouse_bi::specs::kpis() {
        if !narrowed
            .iter()
            .all(|access| builtin_tables_allowed(access, &kpi.sql, &kpi.mart))
        {
            builtin_visible = false;
        }
    }
    for chart in lakehouse_bi::specs::charts() {
        if !narrowed
            .iter()
            .all(|access| builtin_tables_allowed(access, &chart.sql, &chart.mart))
        {
            builtin_visible = false;
        }
    }

    // GOV-17 review R2: a saved SQL source is a governed resource of its own.
    // A narrowed caller must not list/detail/preview a ROOT-folder source whose
    // SQL reads a denied table (or whose SQL no longer parses) merely because
    // its folder is visible. Reuse the same parser and canonical keys as the
    // chart dependency check; fail closed when a statement cannot be resolved.
    let mut hidden_sources: Vec<String> = Vec::new();
    for source in sources.values() {
        if !narrowed
            .iter()
            .all(|access| source_readable(access, &source.sql))
        {
            hidden_sources.push(source.id.clone());
        }
    }
    hidden_sources.sort();
    hidden_sources.dedup();
    if hidden_sources.len() > MAX_SCOPE_IDS {
        // Fail closed: a truncated deny-list could SHOW a denied source's SQL.
        return Err(ApiError::Unavailable(TooManyIds::MESSAGE.to_owned()));
    }

    // GOV-17 review R1: when Main is hidden for ANY reason — a denied built-in
    // tile or a denied stored chart filed on it — its STORED tiles must also
    // disappear from `list_stored_charts`, which `/api/dashboard/specs`,
    // assistant list_charts, search and file export read directly without
    // `get_body`'s built-in filter. `chart_owner_clause` filters the raw stored
    // board column, so the `builtin_visible` flag alone cannot reach that SQL
    // clause (or the in-memory `sees_board` predicate). Add both legacy
    // spellings: they match no real board row and are deduplicated below.
    if !builtin_visible {
        hidden.push(String::new());
        hidden.push(store::DEFAULT_BOARD_ID.to_owned());
    }

    hidden.sort();
    hidden.dedup();
    if hidden.len() > MAX_SCOPE_IDS {
        // Fail closed: a truncated deny-list could SHOW a hidden dashboard.
        return Err(ApiError::Unavailable(TooManyIds::MESSAGE.to_owned()));
    }
    Ok(TableVisibility {
        hidden_boards: hidden,
        builtin_visible,
        hidden_sources,
    })
}

/// Collect every canonical table key (`"schema.table"`) required by dashboard
/// `board_id` (its stored charts, SQL sources, and — for `DEFAULT_BOARD_ID` —
/// the built-in tiles).
///
/// Returns `Ok(None)` when any chart's dependencies cannot be resolved (so the
/// caller fails closed), or `Ok(Some(keys))` with the deduplicated list.
///
/// # Errors
///
/// A classified store error (never upstream text) when `ClickHouse` metadata
/// cannot be read.
pub(crate) async fn board_table_dependencies(
    state: &AppState,
    board_id: &str,
) -> Result<Option<Vec<String>>, ApiError> {
    let canonical = store::canonical_board_id(board_id);
    let system = Viewer::system();
    let (stored, sources) = tokio::try_join!(
        store::list_stored_charts(&state.clickhouse, &system),
        sources::list_sources(&state.clickhouse),
    )
    .map_err(|err| upstream_error::ch_error(&upstream_error::DATABASE, &err))?;
    let sources: HashMap<String, SqlSource> = sources
        .into_iter()
        .map(|source| (source.id.clone(), source))
        .collect();

    let mut tables = Vec::new();
    for chart in stored
        .iter()
        .filter(|c| store::canonical_board_id(&c.board) == canonical)
    {
        let Ok(keys) = stored_chart_tables(chart, &sources) else {
            return Ok(None);
        };
        tables.extend(keys);
    }
    if canonical == store::DEFAULT_BOARD_ID {
        for kpi in lakehouse_bi::specs::kpis() {
            let Ok(keys) = sql_tables(&kpi.sql) else {
                return Ok(None);
            };
            tables.extend(keys);
            if let Some(key) = mart_key(&kpi.mart) {
                tables.push(key);
            }
        }
        for chart in lakehouse_bi::specs::charts() {
            let Ok(keys) = sql_tables(&chart.sql) else {
                return Ok(None);
            };
            tables.extend(keys);
            if let Some(key) = mart_key(&chart.mart) {
                tables.push(key);
            }
        }
    }
    tables.sort();
    tables.dedup();
    Ok(Some(tables))
}

/// Attach a resolved visibility decision to a request viewer. Called by the
/// one resolver in `dashboard_access` so every HTTP and assistant read that
/// goes through `viewer_for`/`scope_for_write` is narrowed consistently.
pub(crate) fn narrow(viewer: Viewer, visibility: &TableVisibility) -> Result<Viewer, ApiError> {
    if visibility.hidden_boards.is_empty()
        && visibility.builtin_visible
        && visibility.hidden_sources.is_empty()
    {
        return Ok(viewer); // the unrestricted fast path is a true no-op
    }
    if visibility.hidden_boards.len() > MAX_SCOPE_IDS
        || visibility.hidden_sources.len() > MAX_SCOPE_IDS
    {
        return Err(ApiError::Unavailable(TooManyIds::MESSAGE.to_owned()));
    }
    Ok(viewer
        .narrowed_by_tables(visibility.hidden_boards.clone(), visibility.builtin_visible)
        .with_hidden_sources(visibility.hidden_sources.clone()))
}

/// `SEC-90` (`LH-GOV-6-02`): fixed, non-leaking refusal reasons when a
/// dashboard manager's live data view is narrower than what a signed embed
/// reads as `Dashboard Viewer`. None of these messages ever carry raw upstream
/// error text, internal policy names, table names, or column names.
pub(crate) const EMBED_COVERAGE_TABLE_ACCESS: &str = "Signed embeds read as the Dashboard Viewer role, which may access tables on this dashboard that your account cannot.";
/// `SEC-90` (`LH-GOV-6-02`): refusal when any of the caller's roles has a
/// column mask or row filter on a table the dashboard reads.
pub(crate) const EMBED_COVERAGE_OBLIGATIONS: &str = "Signed embeds read as the Dashboard Viewer role, which does not apply your account's column masks or row filters on this dashboard.";
/// `SEC-90` (`LH-GOV-6-02`): refusal when any table the dashboard reads lies
/// outside the caller's tenant reach.
pub(crate) const EMBED_COVERAGE_TENANT_REACH: &str =
    "Signed embeds read data outside your organisation's reach on this dashboard.";
/// `SEC-90` (`LH-GOV-6-02`): fail-closed refusal when the dashboard's table
/// dependencies (or an underlying view definition) cannot be verified.
pub(crate) const EMBED_COVERAGE_UNVERIFIED_SOURCES: &str =
    "This dashboard's data sources could not be verified for signed embedding.";

/// Outcome of [`publisher_covers_embed_viewer`] (`SEC-90` / `LH-GOV-6-02`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EmbedPublisherCoverage {
    /// Every table the dashboard depends on is readable by the caller with no
    /// column mask, no row filter, and within the caller's tenant reach.
    Covered,
    /// The caller's live view is narrower than `Dashboard Viewer` (or the
    /// dashboard's data sources could not be verified, failing closed).
    Refused(&'static str),
}

/// Pre-resolved board table dependencies and `ClickHouse` view expansion for
/// [`publisher_covers_input`] (`SEC-90 Opus R1 review fix`, SHOULD-FIX 2).
///
/// Resolving charts, SQL sources, and `system.tables` view definitions is
/// caller-independent, so callers evaluating multiple candidate principals
/// (such as `another_approver_exists`) compute this once per board instead of
/// repeating `ClickHouse` metadata reads per candidate.
#[derive(Debug, Clone)]
pub(crate) enum EmbedCoverageInput {
    /// At least one chart or source could not be resolved to concrete tables
    /// (unparseable SQL, missing SQL source, `dictGet`/`joinGet`, or
    /// unparseable trashed chart spec). Always refuses (fail closed).
    Unverified,
    /// Concrete direct and transitively expanded view tables, plus whether
    /// any view layer could not be verified (`system.tables` lookup error,
    /// missing/unparseable view SQL, unqualified table name, or view depth
    /// overflow).
    Tables(ResolvedCoverageTables),
}

/// Caller-independent result of expanding a board's table keys through
/// `ClickHouse` `system.tables`.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedCoverageTables {
    /// Deduplicated direct + underlying view [`TableKeys`].
    keys: Vec<TableKeys>,
    /// Deduplicated `schema.table` short keys corresponding to `keys`.
    short_tables: Vec<String>,
    /// `SEC-90 Opus R1 review fix` (SHOULD-FIX 1): `true` if a `system.tables`
    /// query errored, a view definition was missing or unparseable, a table
    /// name was unqualified, or view nesting exceeded `MAX_VIEW_DEPTH`. Fails
    /// closed with [`EMBED_COVERAGE_UNVERIFIED_SOURCES`] for any restricted
    /// caller.
    unverified_views: bool,
}

/// `SEC-90` (`LH-GOV-6-02`): whether a dashboard manager trying to mint a
/// `Dashboard Viewer` sample token or turn signed embedding ON covers every
/// table and row that `Dashboard Viewer` would read on `board_id`.
///
/// Signed embeds read as the fixed `Dashboard Viewer` role by design (`WS7` D1,
/// `BI-26` decision 10). Without this guard, a manager whose own roles carry
/// "Only these" table restrictions, column masks, row filters, or narrower
/// tenant reach could escalate their own read access by enabling embedding or
/// minting a 1-hour sample token.
///
/// The check is fail-closed:
/// 1. Every data chart on `board_id` must resolve cleanly to concrete table
///    keys (reusing [`stored_chart_table_keys`], the same dependency extractor
///    `GOV-17` uses). Unparseable SQL, a missing SQL source, or `dictGet`/
///    `joinGet` refuses.
/// 2. Every board table must be readable under the caller's current
///    [`TableAccess`] (`table_access::for_principal`).
/// 3. None of the caller's roles may carry any column mask or row filter on
///    any board table (or on any underlying table of a `ClickHouse` view read
///    by the board), checked through [`PolicyEngineObligations`].
/// 4. Every board table (and underlying view table) must lie within the
///    caller's tenant reach (`routes::query::resolve_reach` +
///    `reachable_names`).
/// 5. If `ClickHouse` `system.tables` view lookup fails or any view definition
///    is missing/unparseable while the caller is restricted, refuses with
///    [`EMBED_COVERAGE_UNVERIFIED_SOURCES`] (`SEC-90 Opus R1 review fix`,
///    SHOULD-FIX 1).
///
/// # Errors
///
/// Returns a classified [`ApiError`] if the board metadata, grants, policies,
/// or tenant scope cannot be read, or if `X-Tenant` names a tenant the caller
/// does not belong to. Never leaks raw upstream error text or policy names.
pub(crate) async fn publisher_covers_embed_viewer(
    state: &AppState,
    principal: &Principal,
    headers: &HeaderMap,
    board_id: &str,
) -> Result<EmbedPublisherCoverage, ApiError> {
    let input = resolve_board_coverage_input(state, board_id).await?;
    publisher_covers_input(state, principal, headers, &input).await
}

/// Resolve `board_id`'s tables and underlying `ClickHouse` view definitions
/// once (`SEC-90 Opus R1 review fix`, SHOULD-FIX 2).
///
/// # Errors
///
/// Returns a classified [`ApiError`] if charts or SQL sources cannot be read
/// from `ClickHouse`.
pub(crate) async fn resolve_board_coverage_input(
    state: &AppState,
    board_id: &str,
) -> Result<EmbedCoverageInput, ApiError> {
    let Some(keys) = board_table_keys(state, board_id).await? else {
        return Ok(EmbedCoverageInput::Unverified);
    };
    Ok(EmbedCoverageInput::Tables(
        resolve_coverage_tables(state, keys).await,
    ))
}

/// Evaluate whether `principal` (with `headers`) covers every table in a
/// pre-resolved [`EmbedCoverageInput`] (`SEC-90 Opus R1 review fix`,
/// BLOCKER 1 / SHOULD-FIX 1 / SHOULD-FIX 2).
///
/// # Errors
///
/// Returns a classified [`ApiError`] if table grants, policy obligations, or
/// tenant reach cannot be read.
pub(crate) async fn publisher_covers_input(
    state: &AppState,
    principal: &Principal,
    headers: &HeaderMap,
    input: &EmbedCoverageInput,
) -> Result<EmbedPublisherCoverage, ApiError> {
    let EmbedCoverageInput::Tables(resolved) = input else {
        return Ok(EmbedPublisherCoverage::Refused(
            EMBED_COVERAGE_UNVERIFIED_SOURCES,
        ));
    };
    if resolved.keys.is_empty() {
        return Ok(EmbedPublisherCoverage::Covered);
    }

    let access = table_access::for_principal(state.pg.as_deref(), principal)
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;
    if !tables_allowed(&access, &resolved.short_tables) {
        return Ok(EmbedPublisherCoverage::Refused(EMBED_COVERAGE_TABLE_ACCESS));
    }

    let reach = crate::routes::query::resolve_reach(state, principal, headers).await?;
    let caller_has_narrow_reach = reach != crate::routes::query::TenantReach::All;
    let engine = PolicyEngineObligations::from_state(state);
    let obligations = engine
        .prefetch_obligations_for_table_keys(&resolved.keys, &principal.role_names)
        .await
        .map_err(policy_engine_error_to_api)?;
    if !obligations.applied().is_empty() {
        return Ok(EmbedPublisherCoverage::Refused(EMBED_COVERAGE_OBLIGATIONS));
    }

    let caller_is_restricted = !access.is_all()
        || obligations.has_any_obligation(&principal.role_names)
        || caller_has_narrow_reach;
    if resolved.unverified_views && caller_is_restricted {
        return Ok(EmbedPublisherCoverage::Refused(
            EMBED_COVERAGE_UNVERIFIED_SOURCES,
        ));
    }

    let reachable =
        crate::routes::query::reachable_names(state, reach, &resolved.short_tables).await?;
    if !resolved
        .short_tables
        .iter()
        .all(|table| reachable.contains(table))
    {
        return Ok(EmbedPublisherCoverage::Refused(EMBED_COVERAGE_TENANT_REACH));
    }
    Ok(EmbedPublisherCoverage::Covered)
}

async fn enforce_coverage_input(
    state: &AppState,
    principal: &Principal,
    headers: &HeaderMap,
    input: &EmbedCoverageInput,
) -> Result<(), ApiError> {
    match publisher_covers_input(state, principal, headers, input).await? {
        EmbedPublisherCoverage::Covered => Ok(()),
        EmbedPublisherCoverage::Refused(reason) => {
            Err(ApiError::PermissionDenied(reason.to_owned()))
        }
    }
}

/// `SEC-90 Opus R1 review fix` (BLOCKER 1): guard creating, editing, or moving
/// a chart onto an already embed-enabled board. Evaluates coverage against the
/// post-write board state (all remaining charts on `spec.board` plus `spec`)
/// before any row is committed.
///
/// # Errors
///
/// Returns `403 Forbidden` with the fixed `SEC-90` refusal sentence when
/// `spec.board` has signed embedding enabled and `principal` does not cover
/// the post-write board, or a classified store error on metadata failure.
pub(crate) async fn check_embed_chart_write(
    state: &AppState,
    principal: &Principal,
    headers: &HeaderMap,
    spec: &StoredChartSpec,
) -> Result<(), ApiError> {
    if !is_board_embed_enabled(state, &spec.board).await? {
        return Ok(());
    }
    let system = Viewer::system();
    let (stored, sources) = tokio::try_join!(
        store::list_stored_charts(&state.clickhouse, &system),
        sources::list_sources(&state.clickhouse),
    )
    .map_err(|err| upstream_error::ch_error(&upstream_error::DATABASE, &err))?;
    let sources: HashMap<String, SqlSource> = sources
        .into_iter()
        .map(|source| (source.id.clone(), source))
        .collect();
    let is_default = is_default_board(&spec.board);
    let mut post_write: Vec<&StoredChartSpec> = stored
        .iter()
        .filter(|c| chart_on_board(c, &spec.board, is_default) && c.spec.id != spec.spec.id)
        .collect();
    post_write.push(spec);
    let input = charts_coverage_input(state, &post_write, &sources, is_default).await;
    enforce_coverage_input(state, principal, headers, &input).await
}

/// `SEC-90 Opus R1 review fix` (BLOCKER 1): guard replacing a board's charts
/// (used by version revert and assistant undo) when `board_id` currently has
/// signed embedding enabled. Evaluates coverage against `post_write_charts`
/// before any chart or board field is written.
///
/// # Errors
///
/// Returns `403 Forbidden` with the fixed `SEC-90` refusal sentence when
/// `board_id` has signed embedding enabled and `principal` does not cover the
/// post-write charts, or a classified store error on metadata failure.
pub(crate) async fn check_embed_board_charts_write(
    state: &AppState,
    principal: &Principal,
    headers: &HeaderMap,
    board_id: &str,
    post_write_charts: &[StoredChartSpec],
) -> Result<(), ApiError> {
    if !is_board_embed_enabled(state, board_id).await? {
        return Ok(());
    }
    let sources = sources::list_sources(&state.clickhouse)
        .await
        .map_err(|err| upstream_error::ch_error(&upstream_error::DATABASE, &err))?;
    let sources: HashMap<String, SqlSource> = sources
        .into_iter()
        .map(|source| (source.id.clone(), source))
        .collect();
    let refs: Vec<&StoredChartSpec> = post_write_charts.iter().collect();
    let input = charts_coverage_input(state, &refs, &sources, is_default_board(board_id)).await;
    enforce_coverage_input(state, principal, headers, &input).await
}

/// `SEC-90 Opus R1 review fix` (BLOCKER 1): guard updating a saved SQL source
/// (`PUT /api/dashboard/sources`) when any embed-enabled board has a chart
/// referencing `source_id`. Evaluates coverage against the post-write source
/// SQL and every affected embed-enabled board before writing.
///
/// # Errors
///
/// Returns `403 Forbidden` with the fixed `SEC-90` refusal sentence when an
/// embed-enabled board uses `source_id` and `principal` does not cover the
/// post-write source/board tables, or a classified store error on failure.
pub(crate) async fn check_embed_source_write(
    state: &AppState,
    principal: &Principal,
    headers: &HeaderMap,
    source_id: &str,
    new_sql: &str,
) -> Result<(), ApiError> {
    let embed_boards = embed_enabled_board_ids(state).await?;
    if embed_boards.is_empty() {
        return Ok(());
    }
    let system = Viewer::system();
    let (stored, sources) = tokio::try_join!(
        store::list_stored_charts(&state.clickhouse, &system),
        sources::list_sources(&state.clickhouse),
    )
    .map_err(|err| upstream_error::ch_error(&upstream_error::DATABASE, &err))?;

    let affected_boards: HashSet<&str> = stored
        .iter()
        .filter(|c| embed_boards.contains(c.board.as_str()) && chart_uses_source(c, source_id))
        .map(|c| c.board.as_str())
        .collect();
    if affected_boards.is_empty() {
        return Ok(());
    }

    let mut post_sources: HashMap<String, SqlSource> = sources
        .into_iter()
        .map(|source| (source.id.clone(), source))
        .collect();
    post_sources
        .entry(source_id.to_owned())
        .and_modify(|s| new_sql.clone_into(&mut s.sql))
        .or_insert_with(|| SqlSource {
            id: source_id.to_owned(),
            title: String::new(),
            sql: new_sql.to_owned(),
            columns: Vec::new(),
            folder_id: String::new(),
            created_by: String::new(),
            updated_at: None,
        });

    let Ok(mut keys) = sql_table_keys(new_sql) else {
        return enforce_coverage_input(state, principal, headers, &EmbedCoverageInput::Unverified)
            .await;
    };
    let affected_charts: Vec<&StoredChartSpec> = stored
        .iter()
        .filter(|c| affected_boards.contains(c.board.as_str()))
        .collect();
    let Some(board_keys) = collect_charts_table_keys(&affected_charts, &post_sources, false) else {
        return enforce_coverage_input(state, principal, headers, &EmbedCoverageInput::Unverified)
            .await;
    };
    keys.extend(board_keys);
    let input = EmbedCoverageInput::Tables(resolve_coverage_tables(state, keys).await);
    enforce_coverage_input(state, principal, headers, &input).await
}

/// `SEC-90 Opus R1 review fix` (BLOCKER 1): guard updating a calculated field,
/// metric, or segment attached to `(source_kind, source_id)` when any
/// embed-enabled board reads that mart or SQL source.
///
/// # Errors
///
/// Returns `403 Forbidden` with the fixed `SEC-90` refusal sentence when an
/// embed-enabled board depends on `(source_kind, source_id)` and `principal`
/// does not cover that board, or a classified store error on failure.
pub(crate) async fn check_embed_source_object_write(
    state: &AppState,
    principal: &Principal,
    headers: &HeaderMap,
    source_kind: lakehouse_bi::fields::SourceKind,
    source_id: &str,
) -> Result<(), ApiError> {
    let embed_boards = embed_enabled_board_ids(state).await?;
    if embed_boards.is_empty() {
        return Ok(());
    }
    let system = Viewer::system();
    let (stored, sources) = tokio::try_join!(
        store::list_stored_charts(&state.clickhouse, &system),
        sources::list_sources(&state.clickhouse),
    )
    .map_err(|err| upstream_error::ch_error(&upstream_error::DATABASE, &err))?;
    let sources: HashMap<String, SqlSource> = sources
        .into_iter()
        .map(|source| (source.id.clone(), source))
        .collect();

    let target_mart = match source_kind {
        lakehouse_bi::fields::SourceKind::Mart => mart_key(source_id),
        lakehouse_bi::fields::SourceKind::SqlSource => None,
    };
    let affected_boards: HashSet<&str> = stored
        .iter()
        .filter(|c| {
            if !embed_boards.contains(c.board.as_str()) {
                return false;
            }
            match source_kind {
                lakehouse_bi::fields::SourceKind::SqlSource => chart_uses_source(c, source_id),
                lakehouse_bi::fields::SourceKind::Mart => {
                    let Some(target) = target_mart.as_deref() else {
                        return false;
                    };
                    stored_chart_table_keys(c, &sources)
                        .map_or(true, |keys| keys.iter().any(|k| k.short == target))
                }
            }
        })
        .map(|c| c.board.as_str())
        .collect();
    if affected_boards.is_empty() {
        return Ok(());
    }
    let affected_charts: Vec<&StoredChartSpec> = stored
        .iter()
        .filter(|c| affected_boards.contains(c.board.as_str()))
        .collect();
    let input = charts_coverage_input(state, &affected_charts, &sources, false).await;
    enforce_coverage_input(state, principal, headers, &input).await
}

/// `SEC-90 Opus R1 review fix` (BLOCKER 1): guard `POST /api/dashboard/trash/restore`.
/// Restoring a chart onto an embed-enabled board, or restoring a trashed board
/// that kept `embed_enabled = 1`, must pass embed publisher coverage before the
/// restore executes.
///
/// # Errors
///
/// Returns `403 Forbidden` with the fixed `SEC-90` refusal sentence when the
/// restore would expose restricted data via signed embedding, or a classified
/// store error on metadata failure.
pub(crate) async fn check_embed_trash_restore(
    state: &AppState,
    principal: &Principal,
    headers: &HeaderMap,
    is_board: bool,
    id: &str,
) -> Result<(), ApiError> {
    let ch = &state.clickhouse;
    if is_board {
        let rows = ch
            .rows(
                &format!(
                    "SELECT embed_enabled FROM console.bi_board FINAL WHERE is_deleted = 2 AND id = {} LIMIT 1",
                    lakehouse_core::ident::SqlLiteral::from(id)
                ),
                None,
            )
            .await
            .map_err(|err| upstream_error::ch_error(&upstream_error::DATABASE, &err))?;
        let embed_enabled = rows
            .first()
            .and_then(|r| r.get("embed_enabled"))
            .is_some_and(|v| {
                v.as_u64() == Some(1)
                    || v.as_str().is_some_and(|s| s == "1")
                    || v.as_bool() == Some(true)
            });
        if !embed_enabled {
            return Ok(());
        }
        let chart_rows = ch
            .rows(
                &format!(
                    "SELECT board, created_by, spec_json FROM console.bi_chart FINAL WHERE is_deleted = 2 AND deleted_with = {}",
                    lakehouse_core::ident::SqlLiteral::from(id)
                ),
                None,
            )
            .await
            .map_err(|err| upstream_error::ch_error(&upstream_error::DATABASE, &err))?;
        let mut trashed_charts = Vec::with_capacity(chart_rows.len());
        for row in &chart_rows {
            let Some(spec) = parse_trashed_chart_row(row, id) else {
                return enforce_coverage_input(
                    state,
                    principal,
                    headers,
                    &EmbedCoverageInput::Unverified,
                )
                .await;
            };
            trashed_charts.push(spec);
        }
        let sources = sources::list_sources(ch)
            .await
            .map_err(|err| upstream_error::ch_error(&upstream_error::DATABASE, &err))?;
        let sources: HashMap<String, SqlSource> = sources
            .into_iter()
            .map(|source| (source.id.clone(), source))
            .collect();
        let refs: Vec<&StoredChartSpec> = trashed_charts.iter().collect();
        let input = charts_coverage_input(state, &refs, &sources, false).await;
        return enforce_coverage_input(state, principal, headers, &input).await;
    }

    let rows = ch
        .rows(
            &format!(
                "SELECT board, created_by, spec_json FROM console.bi_chart FINAL WHERE is_deleted = 2 AND id = {} LIMIT 1",
                lakehouse_core::ident::SqlLiteral::from(id)
            ),
            None,
        )
        .await
        .map_err(|err| upstream_error::ch_error(&upstream_error::DATABASE, &err))?;
    let Some(row) = rows.first() else {
        return Ok(());
    };
    let board = row
        .get("board")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if !is_board_embed_enabled(state, board).await? {
        return Ok(());
    }
    let Some(spec) = parse_trashed_chart_row(row, board) else {
        return enforce_coverage_input(state, principal, headers, &EmbedCoverageInput::Unverified)
            .await;
    };
    check_embed_chart_write(state, principal, headers, &spec).await
}

fn parse_trashed_chart_row(
    row: &serde_json::Map<String, serde_json::Value>,
    fallback_board: &str,
) -> Option<StoredChartSpec> {
    let board = row
        .get("board")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_board);
    let created_by = row
        .get("created_by")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("ui");
    let raw = row.get("spec_json").and_then(serde_json::Value::as_str)?;
    let doc: serde_json::Value = serde_json::from_str(raw).ok()?;
    store::stored_from_document(&doc, board, created_by)
}

fn is_default_board(board_id: &str) -> bool {
    board_id.trim().is_empty() || board_id == store::DEFAULT_BOARD_ID
}

async fn embed_enabled_board_ids(state: &AppState) -> Result<HashSet<String>, ApiError> {
    let boards = store::list_boards(&state.clickhouse, &Viewer::system())
        .await
        .map_err(|err| upstream_error::ch_error(&upstream_error::DATABASE, &err))?;
    Ok(boards
        .into_iter()
        .filter(|b| b.embed_enabled == Some(true))
        .map(|b| b.id)
        .collect())
}

async fn is_board_embed_enabled(state: &AppState, board_id: &str) -> Result<bool, ApiError> {
    if is_default_board(board_id) {
        return Ok(false);
    }
    Ok(embed_enabled_board_ids(state).await?.contains(board_id))
}

fn chart_uses_source(chart: &StoredChartSpec, source_id: &str) -> bool {
    let id = source_id.trim();
    if id.is_empty() {
        return false;
    }
    if chart.spec.sql_source.as_deref().map(str::trim) == Some(id) {
        return true;
    }
    store::sql_sources_named(&chart.def)
        .iter()
        .any(|named| named.trim() == id)
}

async fn charts_coverage_input(
    state: &AppState,
    charts: &[&StoredChartSpec],
    sources: &HashMap<String, SqlSource>,
    include_builtin: bool,
) -> EmbedCoverageInput {
    let Some(keys) = collect_charts_table_keys(charts, sources, include_builtin) else {
        return EmbedCoverageInput::Unverified;
    };
    EmbedCoverageInput::Tables(resolve_coverage_tables(state, keys).await)
}

fn collect_charts_table_keys(
    charts: &[&StoredChartSpec],
    sources: &HashMap<String, SqlSource>,
    include_builtin: bool,
) -> Option<Vec<TableKeys>> {
    let mut seen: HashSet<TableKeys> = HashSet::new();
    let mut out: Vec<TableKeys> = Vec::new();
    let mut push_keys = |keys: Vec<TableKeys>| {
        for key in keys {
            if seen.insert(key.clone()) {
                out.push(key);
            }
        }
    };

    for chart in charts {
        let Ok(keys) = stored_chart_table_keys(chart, sources) else {
            return None;
        };
        push_keys(keys);
    }

    if include_builtin {
        for kpi in lakehouse_bi::specs::kpis() {
            let Ok(keys) = builtin_table_keys(&kpi.sql, &kpi.mart) else {
                return None;
            };
            push_keys(keys);
        }
        for chart in lakehouse_bi::specs::charts() {
            let Ok(keys) = builtin_table_keys(&chart.sql, &chart.mart) else {
                return None;
            };
            push_keys(keys);
        }
    }

    Some(out)
}

/// Expand `initial_keys` through `ClickHouse` `system.tables` view definitions
/// up to `MAX_VIEW_DEPTH` (`SEC-90 Opus R1 review fix`, SHOULD-FIX 1 & 2).
///
/// Tracks `unverified_views` whenever `system.tables` errors, a view has a
/// missing or unparseable definition, a table name is unqualified, or view
/// nesting exceeds `MAX_VIEW_DEPTH`, so restricted callers fail closed with
/// [`EMBED_COVERAGE_UNVERIFIED_SOURCES`].
async fn resolve_coverage_tables(
    state: &AppState,
    initial_keys: Vec<TableKeys>,
) -> ResolvedCoverageTables {
    const MAX_VIEW_DEPTH: usize = 8;
    let mut seen_keys: HashSet<TableKeys> = HashSet::new();
    let mut all_keys: Vec<TableKeys> = Vec::new();
    for key in initial_keys {
        if seen_keys.insert(key.clone()) {
            all_keys.push(key);
        }
    }
    if all_keys.is_empty() {
        return ResolvedCoverageTables {
            keys: Vec::new(),
            short_tables: Vec::new(),
            unverified_views: false,
        };
    }

    let engine = PolicyEngineObligations::from_state(state);
    let mut visited_short: HashSet<String> = all_keys.iter().map(|k| k.short.clone()).collect();
    let mut pending_tables = unique_short_tables(&all_keys);
    let mut unverified_views = false;

    for depth in 0..MAX_VIEW_DEPTH {
        if pending_tables.iter().any(|t| !t.contains('.')) {
            unverified_views = true;
        }
        let views = engine.prefetch_views(&pending_tables).await;
        if views.lookup_failed() {
            unverified_views = true;
            break;
        }
        let (view_underlying, had_unverified) =
            collect_view_underlying_keys_tracking(&pending_tables, &views);
        if had_unverified {
            unverified_views = true;
        }
        let mut next_tables = Vec::new();
        for key in view_underlying {
            if seen_keys.insert(key.clone()) {
                all_keys.push(key.clone());
            }
            if visited_short.insert(key.short.clone()) {
                next_tables.push(key.short);
            }
        }
        if next_tables.is_empty() {
            break;
        }
        pending_tables = next_tables;
        if depth + 1 == MAX_VIEW_DEPTH {
            let tail_views = engine.prefetch_views(&pending_tables).await;
            if tail_views.lookup_failed() {
                unverified_views = true;
            } else {
                let (more, tail_unverified) =
                    collect_view_underlying_keys_tracking(&pending_tables, &tail_views);
                if tail_unverified || !more.is_empty() {
                    unverified_views = true;
                }
            }
        }
    }

    let short_tables = unique_short_tables(&all_keys);
    ResolvedCoverageTables {
        keys: all_keys,
        short_tables,
        unverified_views,
    }
}

/// Collect every deduplicated [`TableKeys`] referenced by `board_id`, from
/// metadata only. Returns `Ok(None)` when any chart on `board_id` has an
/// unresolvable dependency (fail closed).
async fn board_table_keys(
    state: &AppState,
    board_id: &str,
) -> Result<Option<Vec<TableKeys>>, ApiError> {
    let system = Viewer::system();
    let (stored, sources) = tokio::try_join!(
        store::list_stored_charts(&state.clickhouse, &system),
        sources::list_sources(&state.clickhouse),
    )
    .map_err(|err| upstream_error::ch_error(&upstream_error::DATABASE, &err))?;
    let sources: HashMap<String, SqlSource> = sources
        .into_iter()
        .map(|source| (source.id.clone(), source))
        .collect();

    let is_default = is_default_board(board_id);
    let on_board: Vec<&StoredChartSpec> = stored
        .iter()
        .filter(|chart| chart_on_board(chart, board_id, is_default))
        .collect();
    Ok(collect_charts_table_keys(&on_board, &sources, is_default))
}

fn chart_on_board(chart: &StoredChartSpec, board_id: &str, is_default: bool) -> bool {
    if is_default {
        chart.board.trim().is_empty() || chart.board == store::DEFAULT_BOARD_ID
    } else {
        chart.board == board_id
    }
}

fn unique_short_tables(keys: &[TableKeys]) -> Vec<String> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut out = Vec::new();
    for key in keys {
        if seen.insert(key.short.as_str()) {
            out.push(key.short.clone());
        }
    }
    out
}

/// Resolve any `ClickHouse` `View` / `MaterializedView` in `tables` to the
/// underlying tables its defining query reads, and report whether any view had
/// a missing or unparseable definition.
fn collect_view_underlying_keys_tracking(
    tables: &[String],
    views: &dyn SystemTablesCatalog,
) -> (Vec<TableKeys>, bool) {
    let mut seen: HashSet<TableKeys> = HashSet::new();
    let mut out: Vec<TableKeys> = Vec::new();
    let mut unverified = false;
    for table in tables {
        let Some((engine, definition)) = views.engine_and_definition(table) else {
            continue;
        };
        if engine != "View" && engine != "MaterializedView" {
            continue;
        }
        let Some(def_sql) = definition else {
            unverified = true;
            continue;
        };
        let Ok(underlying) = sql_table_keys(&def_sql) else {
            unverified = true;
            continue;
        };
        for key in underlying {
            if seen.insert(key.clone()) {
                out.push(key);
            }
        }
    }
    (out, unverified)
}

/// Test-facing helper preserving the `Option<Vec<TableKeys>>` fail-closed view
/// expansion contract for `caller_is_restricted`.
#[cfg(test)]
fn collect_view_underlying_keys(
    tables: &[String],
    views: &dyn SystemTablesCatalog,
    caller_is_restricted: bool,
) -> Option<Vec<TableKeys>> {
    let (out, unverified) = collect_view_underlying_keys_tracking(tables, views);
    if unverified && caller_is_restricted {
        None
    } else {
        Some(out)
    }
}

fn policy_engine_error_to_api(err: PolicyEngineError) -> ApiError {
    match err {
        PolicyEngineError::Store(store_err) => {
            upstream_error::store(&upstream_error::STORE, &store_err)
                .into_api_error(upstream_error::FailedAs::ServiceUnavailable)
        }
        PolicyEngineError::UnenforceableAuthoredCondition { .. } => {
            ApiError::Unavailable(crate::policy_engine::engine_error_message(&err).to_owned())
        }
        PolicyEngineError::Unparseable => {
            ApiError::Unprocessable(crate::policy_engine::engine_error_message(&err).to_owned())
        }
    }
}

/// A chart filed with an empty board id belongs to the built-in "Main" board.
/// `list_stored_charts` normalizes that empty id to `DEFAULT_BOARD_ID`, so both
/// spellings mean Main here.
fn hide_board(hidden: &mut Vec<String>, builtin_visible: &mut bool, board: &str) {
    if board.trim().is_empty() || board == store::DEFAULT_BOARD_ID {
        // Its tiles live on Main, so hiding the whole board means hiding Main
        // (and, on the `all` aggregate, excluding the filed-on-Main tiles).
        *builtin_visible = false;
    } else {
        hidden.push(board.to_owned());
    }
}

/// A mart name as the canonical `"serving.<mart>"` key the grants hold. An
/// absent/blank mart is not a dependency of its own — the final SQL is.
fn mart_key(mart: &str) -> Option<String> {
    let name = mart.trim().strip_prefix("serving.").unwrap_or(mart.trim());
    (!name.is_empty()).then(|| format!("serving.{name}"))
}

fn mart_table_keys(mart: &str) -> Option<TableKeys> {
    mart_key(mart).map(|key| TableKeys {
        short: key.clone(),
        full: key,
    })
}

/// Every canonical table key a saved chart needs, from its final SQL AND its
/// structured definition. `Err(())` means a required dependency could not be
/// resolved (unparseable SQL, missing SQL source, or a data chart with no SQL)
/// and the caller must fail closed.
fn stored_chart_tables(
    chart: &StoredChartSpec,
    sources: &HashMap<String, SqlSource>,
) -> Result<Vec<String>, ()> {
    stored_chart_table_keys(chart, sources)
        .map(|keys| keys.into_iter().map(|key| key.short).collect())
}

/// Both short and full [`TableKeys`] a saved chart needs, so three-part
/// catalog-scoped policies (`BI-44`) are checked alongside two-part grants.
fn stored_chart_table_keys(
    chart: &StoredChartSpec,
    sources: &HashMap<String, SqlSource>,
) -> Result<Vec<TableKeys>, ()> {
    let mut keys = Vec::new();
    if is_static(chart.spec.kind) {
        // A text/heading/image/web tile genuinely reads no data. There is no
        // dependency to prove, so it cannot hide a board on its own.
        return Ok(keys);
    }
    // A chart built on a saved SQL source can have empty stored SQL: its
    // statement is assembled at read time from the source. Follow the source
    // instead of mistaking that for "no dependency" and hiding the board.
    if !chart.spec.sql.trim().is_empty() {
        keys.extend(sql_table_keys(&chart.spec.sql)?);
    }
    if let Some(key) = mart_table_keys(&chart.spec.mart) {
        keys.push(key);
    }
    definition_table_keys(&chart.def, sources, &mut keys)?;
    if keys.is_empty() {
        // Neither final SQL, mart nor a source proved a table: cannot show
        // that this data chart reads no governed table (fail closed).
        return Err(());
    }
    Ok(keys)
}

/// The dependencies a `ChartInput` adds beyond the final SQL: its own source
/// and joins, and every secondary/combined layer's source and joins.
fn definition_table_keys(
    def: &ChartInput,
    sources: &HashMap<String, SqlSource>,
    keys: &mut Vec<TableKeys>,
) -> Result<(), ()> {
    if let Some(id) = def.sql_source.as_deref() {
        source_table_keys(id, sources, keys)?;
    }
    if let Some(key) = mart_table_keys(&def.mart) {
        keys.push(key);
    }
    for join in def.shape.joins_list() {
        if let Some(key) = mart_table_keys(&join.mart) {
            keys.push(key);
        }
    }
    for layer in def.shape.layers_list() {
        if let Some(key) = mart_table_keys(&layer.mart) {
            keys.push(key);
        }
        if let Some(id) = layer.sql_source.as_deref() {
            source_table_keys(id, sources, keys)?;
        }
        for join in layer.joins.iter().flatten() {
            if let Some(key) = mart_table_keys(&join.mart) {
                keys.push(key);
            }
        }
    }
    Ok(())
}

/// Follow one saved SQL source id to the tables its statement reads. A source
/// that is missing or whose SQL no longer parses is unresolvable (fail closed).
fn source_table_keys(
    id: &str,
    sources: &HashMap<String, SqlSource>,
    keys: &mut Vec<TableKeys>,
) -> Result<(), ()> {
    let id = id.trim();
    if id.is_empty() {
        return Ok(());
    }
    let source = sources.get(id).ok_or(())?;
    keys.extend(sql_table_keys(&source.sql)?);
    Ok(())
}

/// Parse a statement with the ONE parser the policy engine uses; `None` is
/// "cannot prove this reads no governed table", i.e. fail closed.
fn sql_table_keys(sql: &str) -> Result<Vec<TableKeys>, ()> {
    let dialect = ClickHouseDialect {};
    // GOV-17 review R6: FROM/JOIN tables cannot prove the dependencies of
    // dictionary/join lookups or IN <table>. Reuse the policy engine's
    // classifier and hide unresolved metadata rather than treating it as a
    // data-free source. Clock/random functions alone read no hidden table.
    if crate::sql_rewrite::reads_beyond_tables(sql, &dialect).outside_from {
        return Err(());
    }
    crate::sql_rewrite::referenced_table_keys(sql, &dialect).ok_or(())
}

fn sql_tables(sql: &str) -> Result<Vec<String>, ()> {
    sql_table_keys(sql).map(|keys| keys.into_iter().map(|key| key.short).collect())
}

/// Whether every required table key is readable. A key that does not
/// canonicalize to a qualified `schema.table` is refused for a narrowed
/// caller, exactly as `TableAccess::allows_key` does.
fn tables_allowed(access: &TableAccess, keys: &[String]) -> bool {
    keys.iter().all(|key| access.allows_key(key))
}

/// GOV-17 review R2: whether a saved SQL source's statement reads only tables
/// the caller may read. Reuses the one parser and canonical keys as the chart
/// check; unparseable SQL is unresolvable and therefore hidden (fail closed).
/// A genuinely data-free statement reads no governed table and stays visible.
fn source_readable(access: &TableAccess, sql: &str) -> bool {
    sql_tables(sql).is_ok_and(|keys| tables_allowed(access, &keys))
}

fn builtin_table_keys(sql: &str, mart: &str) -> Result<Vec<TableKeys>, ()> {
    let mut keys = sql_table_keys(sql)?;
    if let Some(key) = mart_table_keys(mart) {
        keys.push(key);
    }
    Ok(keys)
}

fn builtin_tables_allowed(access: &TableAccess, sql: &str, mart: &str) -> bool {
    let Ok(keys) = builtin_table_keys(sql, mart) else {
        return false;
    };
    let short: Vec<String> = keys.into_iter().map(|key| key.short).collect();
    tables_allowed(access, &short)
}

/// Kinds that render without reading any table (GOV-17's "genuinely static"
/// exception). Everything else is a data chart whose empty SQL is a broken
/// dependency, not a static tile.
fn is_static(kind: ChartKind) -> bool {
    matches!(
        kind,
        ChartKind::Text | ChartKind::Heading | ChartKind::Image | ChartKind::Web
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use lakehouse_bi::shape::MeasureList;
    use lakehouse_bi::store::ChartSpec;
    use std::collections::HashSet;

    fn listed(tables: &[(&str, &str)]) -> TableAccess {
        let t = tables
            .iter()
            .map(|(s, t)| ((*s).to_owned(), (*t).to_owned()))
            .collect::<HashSet<_>>();
        TableAccess::Listed(t, HashSet::new())
    }

    fn source(id: &str, sql: &str) -> SqlSource {
        SqlSource {
            id: id.to_owned(),
            title: id.to_owned(),
            sql: sql.to_owned(),
            columns: Vec::new(),
            folder_id: String::new(),
            created_by: String::new(),
            updated_at: None,
        }
    }

    fn chart(sql: &str, mart: &str, kind: ChartKind) -> StoredChartSpec {
        StoredChartSpec {
            spec: ChartSpec {
                id: "c".to_owned(),
                title: "c".to_owned(),
                subtitle: None,
                kind,
                mart: mart.to_owned(),
                sql_source: None,
                sql: sql.to_owned(),
                x: String::new(),
                y: lakehouse_bi::specs::ChartY::Single("v".to_owned()),
                series: None,
                map: None,
                lat: None,
                lon: None,
                format: None,
                span: None,
                text: None,
                caption: None,
                target: None,
                click: None,
            },
            source: lakehouse_bi::specs::ChartSource::Ui,
            board: String::new(),
            def: ChartInput {
                title: "c".to_owned(),
                subtitle: None,
                mart: mart.to_owned(),
                sql_source: None,
                kind,
                dimension: String::new(),
                measures: MeasureList::default(),
                breakdown: None,
                map: None,
                lat: None,
                lon: None,
                aggregate: None,
                limit: None,
                order: None,
                span: None,
                board: None,
                text: None,
                caption: None,
                target: None,
                click: None,
                grain: None,
                tables: lakehouse_bi::tables::TableFields::default(),
                shape: lakehouse_bi::shape::ShapeFields::default(),
                style: lakehouse_bi::style::StyleFields::default(),
                types: Box::default(),
            },
            has_year: false,
            created_by: None,
            created_at: None,
        }
    }

    #[test]
    fn final_sql_and_mart_are_both_required_dependencies() {
        let keys = stored_chart_tables(
            &chart("SELECT * FROM serving.allowed", "allowed", ChartKind::Kpi),
            &HashMap::new(),
        )
        .unwrap();
        assert!(keys.iter().any(|k| k == "serving.allowed"));
        let access = listed(&[("serving", "allowed")]);
        assert!(tables_allowed(&access, &keys));
        let narrowed = listed(&[("serving", "other")]);
        assert!(!tables_allowed(&narrowed, &keys));
    }

    #[test]
    fn a_joined_layer_table_is_a_dependency_even_if_final_sql_is_stale() {
        let mut c = chart("SELECT * FROM serving.base", "base", ChartKind::Bar);
        c.def.shape.layers = Some(vec![lakehouse_bi::layers::LayerDef {
            mart: "layer_mart".to_owned(),
            ..Default::default()
        }]);
        let access = listed(&[("serving", "base")]);
        let keys = stored_chart_tables(&c, &HashMap::new()).unwrap();
        assert!(
            !tables_allowed(&access, &keys),
            "the layer's mart is required"
        );
        let access = listed(&[("serving", "base"), ("serving", "layer_mart")]);
        assert!(tables_allowed(&access, &keys));
    }

    #[test]
    fn a_missing_or_broken_sql_source_is_unresolvable() {
        let mut c = chart("", "", ChartKind::Bar);
        c.def.sql_source = Some("s_missing".to_owned());
        assert!(stored_chart_tables(&c, &HashMap::new()).is_err());
        c.def.sql_source = Some("s_broken".to_owned());
        let sources = HashMap::from([(
            "s_broken".to_owned(),
            source("s_broken", "NOT SQL AT ALL ]]"),
        )]);
        assert!(stored_chart_tables(&c, &sources).is_err());
    }

    #[test]
    fn a_sql_sources_tables_are_followed() {
        let mut c = chart("", "", ChartKind::Bar);
        c.def.sql_source = Some("s_1".to_owned());
        let sources = HashMap::from([(
            "s_1".to_owned(),
            source("s_1", "SELECT * FROM serving.source_mart"),
        )]);
        let keys = stored_chart_tables(&c, &sources).unwrap();
        assert!(keys.iter().any(|k| k == "serving.source_mart"));
    }

    /// GOV-17 review R2: a saved SQL source that reads a denied (or unqualified)
    /// table is hidden; a source on an allowed table, a data-free source and a
    /// caller with unrestricted access are not. Unparseable SQL fails closed.
    #[test]
    fn a_sql_source_is_hidden_only_when_its_tables_are_unreadable() {
        let narrowed = listed(&[("serving", "allowed")]);
        assert!(source_readable(&narrowed, "SELECT * FROM serving.allowed"));
        assert!(!source_readable(&narrowed, "SELECT * FROM serving.denied"));
        assert!(!source_readable(&narrowed, "SELECT * FROM unqualified"));
        assert!(!source_readable(&narrowed, "not SQL ]]"));
        assert!(source_readable(&narrowed, "SELECT 1 AS n"));
        let all = TableAccess::All;
        assert!(source_readable(&all, "SELECT * FROM serving.denied"));
    }

    /// GOV-17 review R6: an allowed FROM table must not disguise a lookup
    /// whose actual dependency is outside the table-factor collector.
    #[test]
    fn metadata_hides_unresolved_dictionary_and_join_lookup_dependencies() {
        let access = listed(&[("serving", "allowed")]);
        for sql in [
            "SELECT dictGet('serving.private_dict', 'value', toUInt64(1)) FROM serving.allowed",
            "SELECT joinGet('serving.private_join', 'value', 1) FROM serving.allowed",
        ] {
            assert!(!source_readable(&access, sql), "{sql}");
            assert!(
                stored_chart_tables(&chart(sql, "allowed", ChartKind::Bar), &HashMap::new())
                    .is_err()
            );
        }
        assert!(source_readable(
            &access,
            "SELECT now() FROM serving.allowed"
        ));
    }

    #[test]
    fn a_text_tile_has_no_dependency_and_cannot_hide_a_board() {
        let keys = stored_chart_tables(&chart("", "", ChartKind::Text), &HashMap::new()).unwrap();
        assert_eq!(keys, Vec::<String>::new());
    }

    #[test]
    fn unparseable_final_sql_is_unresolvable() {
        assert!(
            stored_chart_tables(&chart("]] broken", "m", ChartKind::Kpi), &HashMap::new()).is_err()
        );
    }

    #[test]
    fn an_unparseable_builtin_tile_hides_main() {
        let access = listed(&[("serving", "mart_x")]);
        assert!(!builtin_tables_allowed(&access, "]]", "mart_x"));
        assert!(builtin_tables_allowed(
            &access,
            "SELECT 1 FROM serving.mart_x",
            "mart_x"
        ));
        assert!(!builtin_tables_allowed(
            &access,
            "SELECT 1 FROM serving.denied_mart",
            "denied_mart"
        ));
    }

    #[test]
    fn hiding_a_filed_on_main_chart_hides_main_not_a_named_board() {
        let mut hidden = Vec::new();
        let mut builtin = true;
        hide_board(&mut hidden, &mut builtin, "");
        assert_eq!(hidden, Vec::<String>::new());
        assert!(!builtin);
        // `list_stored_charts` normalizes an empty board id to `default`.
        hide_board(&mut hidden, &mut builtin, "default");
        assert!(!builtin);
        hide_board(&mut hidden, &mut builtin, "b1");
        assert_eq!(hidden, ["b1".to_owned()]);
    }

    /// The resolver's output must narrow an `all` viewer too: identity:write
    /// alone cannot bypass a denied table dependency (GOV-17 decision 3).
    #[test]
    fn a_resolved_visibility_narrows_an_all_viewer() {
        let visibility = TableVisibility {
            hidden_boards: vec!["b".to_owned()],
            builtin_visible: false,
            hidden_sources: Vec::new(),
        };
        let viewer = narrow(Viewer::user("u", true), &visibility).unwrap();
        assert!(!viewer.sees_board("b", "", ""));
        assert!(!viewer.builtin_visible());
    }

    struct MapViews(HashMap<String, (String, Option<String>)>);

    impl SystemTablesCatalog for MapViews {
        fn engine_and_definition(&self, table: &str) -> Option<(String, Option<String>)> {
            self.0.get(table).cloned()
        }
    }

    /// `SEC-90`: `ClickHouse` view definitions (`CREATE VIEW ... AS SELECT ...`)
    /// resolve to their underlying tables, and unreadable definitions fail
    /// closed whenever the caller has narrowed table access or any obligation.
    #[test]
    fn view_underlying_tables_resolve_from_create_view_and_fail_closed_when_unreadable() {
        let views = MapViews(HashMap::from([
            (
                "serving.v_sales".to_owned(),
                (
                    "View".to_owned(),
                    Some(
                        "CREATE VIEW serving.v_sales (`id` UInt64) AS SELECT id FROM silver.customers"
                            .to_owned(),
                    ),
                ),
            ),
            ("serving.v_missing".to_owned(), ("View".to_owned(), None)),
            (
                "serving.v_broken".to_owned(),
                ("MaterializedView".to_owned(), Some("]] not sql".to_owned())),
            ),
            (
                "serving.plain".to_owned(),
                ("MergeTree".to_owned(), None),
            ),
        ]));

        let underlying = collect_view_underlying_keys(
            &["serving.v_sales".to_owned(), "serving.plain".to_owned()],
            &views,
            true,
        )
        .unwrap();
        assert_eq!(unique_short_tables(&underlying), vec!["silver.customers"]);

        // Missing or unparseable view definitions fail closed for any restricted
        // caller (narrowed table access, any obligation, or narrowed tenant reach).
        for view in ["serving.v_missing", "serving.v_broken"] {
            assert!(
                collect_view_underlying_keys(&[view.to_owned()], &views, true).is_none(),
                "{view} must fail closed for a restricted caller"
            );
            // An unrestricted caller (all tables, no obligations, full reach) is unaffected.
            assert_eq!(
                collect_view_underlying_keys(&[view.to_owned()], &views, false),
                Some(Vec::new())
            );
        }
    }

    /// `SEC-90` / `BI-44`: three-part catalog-scoped table references retain
    /// both `full` and `short` keys so catalog-scoped policies match.
    #[test]
    fn stored_chart_table_keys_preserves_three_part_catalog_names() {
        let c = chart(
            "SELECT * FROM erp_pg.public.customers",
            "",
            ChartKind::Table,
        );
        let keys = stored_chart_table_keys(&c, &HashMap::new()).unwrap();
        assert!(
            keys.iter()
                .any(|k| { k.short == "public.customers" && k.full == "erp_pg.public.customers" })
        );
    }

    /// `SEC-90 Opus R1 review fix` (SHOULD-FIX 1): when `ClickHouse`
    /// `system.tables` view lookup errors, `resolve_coverage_tables` marks
    /// `unverified_views = true` so restricted callers fail closed with
    /// [`EMBED_COVERAGE_UNVERIFIED_SOURCES`] instead of mistaking the outage
    /// for "not a view".
    #[tokio::test]
    async fn view_lookup_error_fails_closed_for_restricted_callers() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500).set_body_string("simulated CH outage"))
            .mount(&server)
            .await;

        let catalog_tenant = uuid::Uuid::from_u128(0x1111_1111_1111_1111_1111_1111_1111_1111);
        let env = HashMap::from([
            ("CH_URL".to_owned(), server.uri()),
            (
                "DATABASE_URL".to_owned(),
                "not a connection string".to_owned(),
            ),
            ("CATALOG_TENANT_ID".to_owned(), catalog_tenant.to_string()),
        ]);
        let state = AppState::new(crate::config::Config::from_map(&env).unwrap());

        let resolved = resolve_coverage_tables(
            &state,
            vec![TableKeys {
                short: "serving.v_sales".to_owned(),
                full: "serving.v_sales".to_owned(),
            }],
        )
        .await;
        assert!(
            resolved.unverified_views,
            "system.tables HTTP 500 must mark views unverified"
        );
        let input = EmbedCoverageInput::Tables(resolved);

        // Restricted caller (narrow tenant reach: not in catalog tenant, not `*:*`).
        let restricted = Principal {
            id: lakehouse_auth::PrincipalId::User(uuid::Uuid::from_u128(1)),
            tenant_ids: vec![uuid::Uuid::from_u128(2)],
            display_name: "Restricted".to_owned(),
            permissions: lakehouse_auth::PermissionSet::parse("dashboard:read, dashboard:write"),
            provider: "session".to_owned(),
            must_change_password: false,
            role_names: vec!["analyst".to_owned()],
        };
        let verdict = publisher_covers_input(&state, &restricted, &HeaderMap::new(), &input)
            .await
            .unwrap();
        assert_eq!(
            verdict,
            EmbedPublisherCoverage::Refused(EMBED_COVERAGE_UNVERIFIED_SOURCES)
        );

        // Unrestricted caller (`*:*`, full tenant reach, no obligations, all tables).
        let unrestricted = Principal {
            id: lakehouse_auth::PrincipalId::User(uuid::Uuid::from_u128(3)),
            tenant_ids: vec![catalog_tenant],
            display_name: "Admin".to_owned(),
            permissions: lakehouse_auth::PermissionSet::parse("*:*"),
            provider: "session".to_owned(),
            must_change_password: false,
            role_names: vec!["Platform Admin".to_owned()],
        };
        let admin_verdict =
            publisher_covers_input(&state, &unrestricted, &HeaderMap::new(), &input)
                .await
                .unwrap();
        assert_eq!(admin_verdict, EmbedPublisherCoverage::Covered);
    }
}
