//! Authoritative Bronze catalog inventory backed by `Lakekeeper`'s `bronze`
//! namespace (`DATA-67`, Track B / Root Cause B of `LH-GOV-6-04` and
//! `LH-EXTRA-14`).
//!
//! # Why this module exists
//!
//! Previously, Bronze catalog listing, search, asset detail, Roles table-access
//! picking, profiling, sampling, and dropping relied solely on `ClickHouse`
//! `bronze_meta` / `bronze_meta_sec` registry rows. Whenever an Iceberg table
//! existed in `Lakekeeper`'s `bronze` namespace without a matching `bronze_meta`
//! row (for instance after a file upload or connector run whose `ClickHouse`
//! registry write had not happened or failed), the table vanished from the
//! catalog, search, and Roles picker, and direct asset/profile/sample/drop
//! routes returned 404.
//!
//! This module makes `Lakekeeper`'s `bronze` namespace the authoritative source
//! of truth for Bronze Iceberg tables, joining each table with:
//!
//! - `ClickHouse` `bronze_meta` / `bronze_meta_sec` registry metadata (display
//!   name, description, tags/frequency, row count when registered), and
//! - `PostgreSQL` `upload_table_claim` tenant ownership (enforced uniformly via
//!   `tableKey = "bronze.<table_name>"` through [`crate::routes::query::reachable_names`]).
//!
//! When a `Lakekeeper` table has no `bronze_meta` row, it still appears with
//! its canonical slug ([`bronze_slug`]), `rows: null` (never a fabricated `0`),
//! and columns derived from its `Iceberg` schema metadata. When `Lakekeeper` is
//! unreachable, callers fall back to `bronze_meta` rows and emit
//! `bronzeListing: "partial"` so callers know the listing is degraded.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat};
use iceberg::{NamespaceIdent, TableIdent};
use lakehouse_core::ApiError;
use lakehouse_core::ident::{Ident, SqlLiteral};
use lakehouse_iceberg::IcebergClient;
use lakehouse_iceberg::rest::{self, RestError};
use tokio::time::Instant;

use crate::bounded;
use crate::lakehouse_catalog::{self, CatalogAccessError};
use crate::routes::catalog::NOT_IN_PRIMARY;
use crate::routes::support::str_col;
use crate::state::AppState;
use crate::upstream_error;

/// The `Iceberg` namespace every Bronze table lives in.
pub const BRONZE_NAMESPACE: &str = "bronze";

/// Default `ClickHouse` `DataLakeCatalog` database name for querying `Iceberg`
/// Bronze tables when `ICEBERG_QUERY_DB` is unset (`AI-38`).
pub const DEFAULT_ICEBERG_QUERY_DB: &str = "icecat_api";

/// Bounded wall-clock budget for listing `Lakekeeper`'s `bronze` namespace on
/// catalog reads. Long enough for a cold catalog call; short enough that an
/// unreachable `Lakekeeper` degrades to `bronzeListing: "partial"` without
/// stalling the page.
const INVENTORY_LIST_BUDGET: Duration = Duration::from_secs(2);

/// Bounded wall-clock budget for resolving one Bronze table by slug or
/// `bronze.<table>` key against `Lakekeeper`.
const RESOLVE_BUDGET: Duration = Duration::from_secs(3);

/// Bounded wall-clock budget and concurrency cap for loading `Iceberg` schema
/// columns for unregistered Bronze tables during search-snapshot builds.
const COLUMN_LOAD_BUDGET: Duration = Duration::from_secs(2);
const COLUMN_LOAD_MAX_CONCURRENT: usize = 8;

/// `ClickHouse` SQL identifier for querying a Bronze `Iceberg` table through
/// the configured `DataLakeCatalog` database (defaulting to
/// [`DEFAULT_ICEBERG_QUERY_DB`]), e.g. ``icecat_api.`bronze.orders` ``
/// (`AI-38`).
///
/// Returns `None` when `table_name` is empty or contains backticks or control
/// characters that cannot be safely quoted in a `ClickHouse` identifier.
#[must_use]
pub fn query_sql_ident(iceberg_db: Option<&Ident>, table_name: &str) -> Option<String> {
    if table_name.is_empty() || table_name.chars().any(|c| c == '`' || c.is_control()) {
        return None;
    }
    let db = iceberg_db.map_or(DEFAULT_ICEBERG_QUERY_DB, Ident::as_str);
    Some(format!("{db}.`{BRONZE_NAMESPACE}.{table_name}`"))
}

/// Canonical catalog slug for a Bronze `Iceberg` table name (`DATA-67`).
///
/// Must stay in lockstep with `dagster/dispar_orchestrate/connector_catalog.py`
/// (`bronze_slug`) and `ops/fixtures/bronze_slug_cases.json`.
#[must_use]
pub fn bronze_slug(table_name: &str) -> String {
    table_name.replace('_', "-")
}

/// Whether `name` is an internal `dlt` bookkeeping column hidden from catalog
/// schemas and column counts (matching `connector_catalog.py`).
#[must_use]
pub fn is_dlt_internal_column(name: &str) -> bool {
    name.starts_with("_dlt_")
}

/// User-visible `(name, data_type)` columns from an `Iceberg` [`rest::TableDetail`],
/// preserving schema field order and excluding internal `_dlt_*` columns.
#[must_use]
pub fn visible_iceberg_columns(detail: &rest::TableDetail) -> Vec<(String, String)> {
    detail
        .schema
        .iter()
        .filter(|field| !is_dlt_internal_column(&field.name))
        .map(|field| (field.name.clone(), field.r#type.clone()))
        .collect()
}

/// Commit timestamp (epoch milliseconds) of the table's `current_snapshot()`,
/// if any (`DATA-67` review fix, `SHOULD-FIX S1`).
///
/// Uses [`rest::TableDetail::last_updated_ms`] rather than `snapshots.last()`
/// so a rollback reports the snapshot the table currently serves.
#[must_use]
pub fn current_snapshot_ms(detail: &rest::TableDetail) -> Option<i64> {
    detail.last_updated_ms
}

/// Formats an epoch-millisecond timestamp as an RFC 3339 UTC string
/// (`YYYY-MM-DDTHH:MM:SSZ`), or `None` when out of range.
#[must_use]
pub fn format_epoch_ms_rfc3339(ms: i64) -> Option<String> {
    DateTime::from_timestamp_millis(ms).map(|dt| dt.to_rfc3339_opts(SecondsFormat::Secs, true))
}

/// Whether the Bronze catalog listing reflects a live `Lakekeeper` read or
/// degraded to `ClickHouse` `bronze_meta` registry rows only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BronzeListingStatus {
    /// `Lakekeeper`'s `bronze` namespace answered authoritatively.
    Complete,
    /// `Lakekeeper` was unreachable or timed out; the response fell back to
    /// `ClickHouse` `bronze_meta` rows and must signal `bronzeListing: "partial"`.
    Partial,
}

impl BronzeListingStatus {
    /// Wire value for the `bronzeListing` response field.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Partial => "partial",
        }
    }

    /// `true` when `Lakekeeper` could not be listed and the caller should emit
    /// `"bronzeListing": "partial"`.
    #[must_use]
    pub const fn is_partial(self) -> bool {
        matches!(self, Self::Partial)
    }
}

/// Authoritative Bronze table listing from `Lakekeeper`'s `bronze` namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BronzeInventory {
    /// Sorted Bronze table names currently present in `Lakekeeper`'s `bronze`
    /// namespace. Empty when [`Self::status`] is [`BronzeListingStatus::Partial`].
    pub tables: Vec<String>,
    /// Whether `Lakekeeper` answered or the listing degraded to `bronze_meta`.
    pub status: BronzeListingStatus,
}

impl BronzeInventory {
    /// Builds a complete inventory from a `Lakekeeper` table list, sorted
    /// deterministically.
    #[must_use]
    pub fn complete(mut tables: Vec<String>) -> Self {
        tables.sort();
        tables.dedup();
        Self {
            tables,
            status: BronzeListingStatus::Complete,
        }
    }

    /// Builds a degraded inventory indicating `Lakekeeper` was unreachable.
    #[must_use]
    pub const fn partial() -> Self {
        Self {
            tables: Vec::new(),
            status: BronzeListingStatus::Partial,
        }
    }
}

/// One resolved Bronze asset identifier — backed either by a `bronze_meta`
/// registry row or directly by a table in `Lakekeeper`'s `bronze` namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBronze {
    /// Catalog slug for this Bronze asset.
    pub slug: String,
    /// Physical table name in `Lakekeeper`'s `bronze` namespace.
    pub table_name: String,
    /// `true` when a `bronze_meta` / `bronze_meta_sec` registry row backed the
    /// lookup; `false` when resolved directly from `Lakekeeper`.
    pub registered: bool,
}

/// Full `Lakekeeper` table detail resolved for a Bronze asset that has no
/// `bronze_meta` registry row.
#[derive(Debug)]
pub struct LakekeeperBronzeTable {
    /// Canonical catalog slug ([`bronze_slug`]).
    pub slug: String,
    /// Physical table name in `Lakekeeper`'s `bronze` namespace.
    pub table_name: String,
    /// Loaded `Iceberg` metadata (schema, snapshots, stats).
    pub detail: rest::TableDetail,
}

/// Lists all tables currently in `Lakekeeper`'s `bronze` namespace.
///
/// Always performs a bounded live check against `Lakekeeper` so newly created
/// Bronze tables appear immediately and `Lakekeeper` outages are surfaced
/// honestly as [`BronzeListingStatus::Partial`]. On success, primes
/// [`AppState::bronze_stats_cache`] with the table-name set so downstream
/// enrichment avoids a redundant `list_table_idents` round trip on the same
/// request.
pub async fn list_bronze_tables(state: &AppState) -> BronzeInventory {
    let Ok(bronze_ns) = NamespaceIdent::from_strs([BRONZE_NAMESPACE]) else {
        return BronzeInventory::partial();
    };
    let inventory = list_bronze_tables_with(INVENTORY_LIST_BUDGET, &bronze_ns, || {
        lakehouse_catalog::client(state)
    })
    .await;
    if !inventory.status.is_partial() {
        let names: HashSet<String> = inventory.tables.iter().cloned().collect();
        state
            .bronze_stats_cache
            .put_bronze_table_names(names, Instant::now());
    }
    inventory
}

/// Injectable core of [`list_bronze_tables`] so unit tests can exercise timeout
/// and connection-failure degradation to [`BronzeListingStatus::Partial`]
/// without a live `Lakekeeper`.
async fn list_bronze_tables_with<ConnectFut>(
    budget: Duration,
    bronze_ns: &NamespaceIdent,
    connect: impl FnOnce() -> ConnectFut,
) -> BronzeInventory
where
    ConnectFut: Future<Output = Result<Arc<IcebergClient>, CatalogAccessError>>,
{
    let start = Instant::now();
    let client = match tokio::time::timeout(budget, connect()).await {
        Ok(Ok(client)) => client,
        Ok(Err(err)) => {
            tracing::warn!(
                ?err,
                "bronze inventory: could not connect to Lakekeeper; falling back to bronze_meta (bronzeListing=partial)"
            );
            return BronzeInventory::partial();
        }
        Err(_elapsed) => {
            tracing::warn!(
                "bronze inventory: connecting to Lakekeeper exceeded budget; falling back to bronze_meta (bronzeListing=partial)"
            );
            return BronzeInventory::partial();
        }
    };

    let remaining = budget.saturating_sub(Instant::now().saturating_duration_since(start));
    match tokio::time::timeout(remaining, rest::list_table_idents(&client, bronze_ns)).await {
        Ok(Ok(idents)) => {
            let tables = idents
                .into_iter()
                .map(|ident| ident.name().to_owned())
                .collect();
            BronzeInventory::complete(tables)
        }
        Ok(Err(RestError::NotFound)) => {
            // Lakekeeper answered authoritatively that the `bronze` namespace
            // does not exist yet — zero Bronze tables, not an outage.
            BronzeInventory::complete(Vec::new())
        }
        Ok(Err(err)) => {
            tracing::warn!(
                ?err,
                "bronze inventory: could not list Lakekeeper bronze namespace; falling back to bronze_meta (bronzeListing=partial)"
            );
            BronzeInventory::partial()
        }
        Err(_elapsed) => {
            tracing::warn!(
                "bronze inventory: listing Lakekeeper bronze namespace exceeded budget; falling back to bronze_meta (bronzeListing=partial)"
            );
            BronzeInventory::partial()
        }
    }
}

/// Returns `(slug, table_name)` pairs for every table in `lakekeeper_tables`
/// that is not already represented in `ClickHouse` `bronze_meta` (matched
/// either by `table_name` or by its canonical slug).
///
/// Preserves the order of `lakekeeper_tables` (already sorted by
/// [`BronzeInventory::complete`]) and guarantees no duplicate slug or table is
/// emitted when a `bronze_meta` row already covers that table.
#[must_use]
pub fn unregistered_bronze_tables<S1: std::hash::BuildHasher, S2: std::hash::BuildHasher>(
    lakekeeper_tables: &[String],
    registered_table_names: &HashSet<&str, S1>,
    registered_slugs: &HashSet<&str, S2>,
) -> Vec<(String, String)> {
    let mut seen_slugs: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for table in lakekeeper_tables {
        if table.is_empty() || registered_table_names.contains(table.as_str()) {
            continue;
        }
        let slug = bronze_slug(table);
        if registered_slugs.contains(slug.as_str()) || !seen_slugs.insert(slug.clone()) {
            continue;
        }
        out.push((slug, table.clone()));
    }
    out
}

/// Resolves a live Bronze catalog identifier — either a slug (e.g.
/// `sales-2026`) or a qualified key (`bronze.sales_2026`) — against
/// `ClickHouse` `bronze_meta` and `Lakekeeper`'s `bronze` namespace.
///
/// Primary `bronze_meta` precedence (`DATA-40` / `DATA-42`) is preserved when
/// the dataset is registered. When no `bronze_meta` row exists, `Lakekeeper`'s
/// live `bronze` namespace is queried so unregistered `Iceberg` tables resolve
/// identically for profile, sample, drop, and table-access/tenant-reach checks.
///
/// For restore (`DATA-55`), use [`resolve_with_dropped_fallback`], which also
/// checks unexpired `PostgreSQL` `upload_table_drop` records when a dropped
/// unregistered Bronze table is no longer in `Lakekeeper`'s live namespace
/// (`DATA-67` review fix, `BLOCKER B1`).
///
/// # Errors
///
/// Returns [`ApiError::NotFound`] when neither `bronze_meta` nor `Lakekeeper`'s
/// `bronze` namespace holds a matching Bronze table, or a classified
/// `ClickHouse` error when the `bronze_meta` read itself fails.
pub async fn resolve(state: &AppState, id: &str) -> Result<ResolvedBronze, ApiError> {
    if let Some(raw_table) = id.strip_prefix("bronze.") {
        if raw_table.is_empty() {
            return Err(ApiError::NotFound(
                crate::routes::catalog::ASSET_NOT_FOUND.to_owned(),
            ));
        }
        if let Some(found) = lookup_registry_by_table_name(state, raw_table).await? {
            return Ok(found);
        }
        if lakekeeper_table_exists(state, raw_table).await {
            return Ok(ResolvedBronze {
                slug: bronze_slug(raw_table),
                table_name: raw_table.to_owned(),
                registered: false,
            });
        }
        return Err(ApiError::NotFound(
            crate::routes::catalog::ASSET_NOT_FOUND.to_owned(),
        ));
    }

    if let Some(found) = lookup_registry_by_slug(state, id).await? {
        return Ok(found);
    }

    if let Some(table_name) = resolve_slug_in_lakekeeper(state, id).await {
        return Ok(ResolvedBronze {
            slug: bronze_slug(&table_name),
            table_name,
            registered: false,
        });
    }

    Err(ApiError::NotFound(
        crate::routes::catalog::ASSET_NOT_FOUND.to_owned(),
    ))
}

/// How a Bronze restore identifier was resolved (`DATA-67` review fix,
/// `BLOCKER B1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreResolution {
    /// Resolved through `ClickHouse` `bronze_meta` or `Lakekeeper`'s live
    /// `bronze` namespace.
    Live(ResolvedBronze),
    /// Resolved through an unexpired `PostgreSQL` `upload_table_drop` record
    /// for an unregistered Bronze table that was soft-deleted from
    /// `Lakekeeper`.
    DroppedUpload(lakehouse_store::uploads::TableDrop),
}

impl RestoreResolution {
    /// Physical Bronze table name in `Lakekeeper`'s `bronze` namespace.
    #[must_use]
    pub fn table_name(&self) -> &str {
        match self {
            Self::Live(resolved) => &resolved.table_name,
            Self::DroppedUpload(record) => &record.bronze_table,
        }
    }
}

/// Resolves a Bronze identifier for `GET`/`POST /api/catalog/{id}/restore`
/// (`DATA-67` review fix, `BLOCKER B1`).
///
/// Tries [`resolve`] (`bronze_meta` + `Lakekeeper`'s live `bronze` namespace)
/// first. When live resolution returns [`ApiError::NotFound`], falls back to
/// unexpired `PostgreSQL` `upload_table_drop` records (matching exact
/// `bronze_table` for `bronze.<table>` or canonical `bronze_slug(bronze_table)`
/// for a slug id) so an unregistered Bronze table dropped via
/// `routes::catalog_drop` remains inspectable and restorable throughout its
/// 7-day soft-delete window.
///
/// Callers must still enforce tenant reach (`SEC-20`), drop-record tenant
/// ownership, and role table access (`GOV-7`) on the returned resolution.
///
/// # Errors
///
/// Returns [`ApiError::NotFound`] when neither live resolution nor unexpired
/// `upload_table_drop` records match `id`, or a classified `ClickHouse` /
/// `PostgreSQL` error when either lookup fails.
pub async fn resolve_with_dropped_fallback(
    state: &AppState,
    id: &str,
) -> Result<RestoreResolution, ApiError> {
    match resolve(state, id).await {
        Ok(found) => return Ok(RestoreResolution::Live(found)),
        Err(ApiError::NotFound(_)) => {}
        Err(err) => return Err(err),
    }

    let Some(pool) = state.pg.as_deref() else {
        return Err(ApiError::NotFound(
            crate::routes::catalog::ASSET_NOT_FOUND.to_owned(),
        ));
    };

    let dropped = if let Some(raw_table) = id.strip_prefix("bronze.") {
        if raw_table.is_empty() {
            return Err(ApiError::NotFound(
                crate::routes::catalog::ASSET_NOT_FOUND.to_owned(),
            ));
        }
        lakehouse_store::uploads::dropped_table(pool, raw_table).await?
    } else {
        lakehouse_store::uploads::dropped_table_by_slug(pool, id).await?
    };

    dropped
        .map(RestoreResolution::DroppedUpload)
        .ok_or_else(|| ApiError::NotFound(crate::routes::catalog::ASSET_NOT_FOUND.to_owned()))
}

/// Loads full `Iceberg` table detail from `Lakekeeper`'s `bronze` namespace for
/// a Bronze asset `id` (slug or `bronze.<table_name>`) that has no
/// `bronze_meta` registry row.
///
/// Returns `None` if no matching table exists in `Lakekeeper` or if
/// `Lakekeeper` is unreachable.
pub async fn load_lakekeeper_table_for_id(
    state: &AppState,
    id: &str,
) -> Option<LakekeeperBronzeTable> {
    let bronze_ns = NamespaceIdent::from_strs([BRONZE_NAMESPACE]).ok()?;
    let start = Instant::now();
    let client = match tokio::time::timeout(RESOLVE_BUDGET, lakehouse_catalog::client(state)).await
    {
        Ok(Ok(client)) => client,
        Ok(Err(err)) => {
            tracing::warn!(?err, id, "bronze detail: could not connect to Lakekeeper");
            return None;
        }
        Err(_elapsed) => {
            tracing::warn!(id, "bronze detail: connecting to Lakekeeper timed out");
            return None;
        }
    };

    if let Some(raw_table) = id.strip_prefix("bronze.") {
        if raw_table.is_empty() {
            return None;
        }
        return load_detail_within_budget(&client, &bronze_ns, raw_table, start, RESOLVE_BUDGET)
            .await
            .map(|detail| LakekeeperBronzeTable {
                slug: bronze_slug(raw_table),
                table_name: raw_table.to_owned(),
                detail,
            });
    }

    // Fast path: canonical snake_case table name (`slug.replace('-', "_")`).
    let candidate = id.replace('-', "_");
    if let Some(detail) =
        load_detail_within_budget(&client, &bronze_ns, &candidate, start, RESOLVE_BUDGET).await
    {
        return Some(LakekeeperBronzeTable {
            slug: bronze_slug(&candidate),
            table_name: candidate,
            detail,
        });
    }

    // Fallback for tables whose physical Iceberg name contains literal hyphens
    // (e.g. `foo-bar_baz` -> slug `foo-bar-baz`): list the `bronze` namespace
    // and find a table whose canonical slug matches `id`.
    if !id.contains('-') {
        return None;
    }
    let remaining = RESOLVE_BUDGET.saturating_sub(Instant::now().saturating_duration_since(start));
    let idents =
        match tokio::time::timeout(remaining, rest::list_table_idents(&client, &bronze_ns)).await {
            Ok(Ok(idents)) => idents,
            Ok(Err(RestError::NotFound)) => return None,
            Ok(Err(err)) => {
                tracing::warn!(
                    ?err,
                    id,
                    "bronze detail: could not list Lakekeeper bronze namespace"
                );
                return None;
            }
            Err(_elapsed) => {
                tracing::warn!(
                    id,
                    "bronze detail: listing Lakekeeper bronze namespace timed out"
                );
                return None;
            }
        };
    let matched = idents
        .into_iter()
        .map(|ident| ident.name().to_owned())
        .find(|name| name != &candidate && (bronze_slug(name) == id || name == id))?;
    load_detail_within_budget(&client, &bronze_ns, &matched, start, RESOLVE_BUDGET)
        .await
        .map(|detail| LakekeeperBronzeTable {
            slug: bronze_slug(&matched),
            table_name: matched,
            detail,
        })
}

/// Loads `Iceberg` schema columns (excluding `_dlt_*`) for Bronze `(slug,
/// table_name)` pairs that are not yet present in `existing_columns`, so
/// catalog search indexes unregistered `Lakekeeper` tables' columns too.
pub async fn load_unregistered_columns<S: std::hash::BuildHasher>(
    state: &AppState,
    bronze_pairs: &[(String, String)],
    existing_columns: &HashMap<String, Vec<(String, String)>, S>,
) -> HashMap<String, Vec<(String, String)>> {
    let missing: Vec<(String, String)> = bronze_pairs
        .iter()
        .filter(|(slug, table)| !table.is_empty() && !existing_columns.contains_key(slug))
        .cloned()
        .collect();
    if missing.is_empty() {
        return HashMap::new();
    }
    let Ok(bronze_ns) = NamespaceIdent::from_strs([BRONZE_NAMESPACE]) else {
        return HashMap::new();
    };
    let start = Instant::now();
    let client = match tokio::time::timeout(COLUMN_LOAD_BUDGET, lakehouse_catalog::client(state))
        .await
    {
        Ok(Ok(client)) => client,
        Ok(Err(err)) => {
            tracing::warn!(
                ?err,
                "bronze search columns: could not connect to Lakekeeper; skipping Iceberg column index"
            );
            return HashMap::new();
        }
        Err(_elapsed) => {
            tracing::warn!(
                "bronze search columns: connecting to Lakekeeper timed out; skipping Iceberg column index"
            );
            return HashMap::new();
        }
    };

    let remaining =
        COLUMN_LOAD_BUDGET.saturating_sub(Instant::now().saturating_duration_since(start));
    let loaded = bounded::run_with_budget(
        missing,
        remaining,
        COLUMN_LOAD_MAX_CONCURRENT,
        move |(slug, table_name): (String, String)| {
            let client = Arc::clone(&client);
            let ident = TableIdent::new(bronze_ns.clone(), table_name);
            async move {
                let detail = rest::load_table_detail(&client, &ident).await.ok()?;
                let cols: Vec<(String, String)> = visible_iceberg_columns(&detail)
                    .into_iter()
                    .map(|(name, _dtype)| (name, String::new()))
                    .collect();
                Some((slug, cols))
            }
        },
    )
    .await;

    let mut out = HashMap::with_capacity(loaded.len());
    for (_pair, (slug, cols)) in loaded {
        if !cols.is_empty() {
            out.insert(slug, cols);
        }
    }
    out
}

/// Loads `Iceberg` `(name, data_type)` columns (excluding `_dlt_*`) for the
/// named Bronze tables in `Lakekeeper`, keyed by physical table name (`AI-38`).
///
/// Uses the same wall-clock budget and concurrency cap as
/// [`load_unregistered_columns`]. Tables that time out or fail to load are
/// simply omitted from the returned map so callers degrade gracefully.
pub async fn load_iceberg_column_types(
    state: &AppState,
    tables: &[String],
) -> HashMap<String, Vec<(String, String)>> {
    let unique: Vec<String> = tables
        .iter()
        .filter(|name| !name.is_empty())
        .cloned()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    if unique.is_empty() {
        return HashMap::new();
    }
    let Ok(bronze_ns) = NamespaceIdent::from_strs([BRONZE_NAMESPACE]) else {
        return HashMap::new();
    };
    let start = Instant::now();
    let client = match tokio::time::timeout(COLUMN_LOAD_BUDGET, lakehouse_catalog::client(state))
        .await
    {
        Ok(Ok(client)) => client,
        Ok(Err(err)) => {
            tracing::warn!(
                ?err,
                "bronze column types: could not connect to Lakekeeper; omitting Iceberg columns"
            );
            return HashMap::new();
        }
        Err(_elapsed) => {
            tracing::warn!(
                "bronze column types: connecting to Lakekeeper timed out; omitting Iceberg columns"
            );
            return HashMap::new();
        }
    };

    let remaining =
        COLUMN_LOAD_BUDGET.saturating_sub(Instant::now().saturating_duration_since(start));
    let loaded = bounded::run_with_budget(
        unique,
        remaining,
        COLUMN_LOAD_MAX_CONCURRENT,
        move |table_name: String| {
            let client = Arc::clone(&client);
            let ident = TableIdent::new(bronze_ns.clone(), table_name.clone());
            async move {
                let detail = rest::load_table_detail(&client, &ident).await.ok()?;
                let cols = visible_iceberg_columns(&detail);
                Some((table_name, cols))
            }
        },
    )
    .await;

    let mut out = HashMap::with_capacity(loaded.len());
    for (_input, (table_name, cols)) in loaded {
        if !cols.is_empty() {
            out.insert(table_name, cols);
        }
    }
    out
}

async fn lookup_registry_by_slug(
    state: &AppState,
    slug: &str,
) -> Result<Option<ResolvedBronze>, ApiError> {
    let escaped = SqlLiteral::from(slug);
    let sql = format!(
        "SELECT table_name FROM lake.`bronze_meta.dataset_sync` FINAL WHERE slug = {escaped}
         UNION ALL SELECT table_name FROM lake.`bronze_meta_sec.dataset_sync` FINAL WHERE slug = {escaped}
         AND slug {NOT_IN_PRIMARY}
         LIMIT 1"
    );
    let rows = state
        .clickhouse
        .rows(&sql, None)
        .await
        .map_err(|e| upstream_error::ch_error(&upstream_error::DATABASE, &e))?;
    Ok(rows.first().map(|row| ResolvedBronze {
        slug: slug.to_owned(),
        table_name: str_col(row, "table_name").to_owned(),
        registered: true,
    }))
}

async fn lookup_registry_by_table_name(
    state: &AppState,
    table_name: &str,
) -> Result<Option<ResolvedBronze>, ApiError> {
    let escaped = SqlLiteral::from(table_name);
    let sql = format!(
        "SELECT slug, table_name FROM lake.`bronze_meta.dataset_sync` FINAL WHERE table_name = {escaped}
         UNION ALL SELECT slug, table_name FROM lake.`bronze_meta_sec.dataset_sync` FINAL WHERE table_name = {escaped}
         AND slug {NOT_IN_PRIMARY}
         LIMIT 1"
    );
    let rows = state
        .clickhouse
        .rows(&sql, None)
        .await
        .map_err(|e| upstream_error::ch_error(&upstream_error::DATABASE, &e))?;
    Ok(rows.first().map(|row| ResolvedBronze {
        slug: str_col(row, "slug").to_owned(),
        table_name: str_col(row, "table_name").to_owned(),
        registered: true,
    }))
}

async fn lakekeeper_table_exists(state: &AppState, table_name: &str) -> bool {
    let Ok(bronze_ns) = NamespaceIdent::from_strs([BRONZE_NAMESPACE]) else {
        return false;
    };
    let start = Instant::now();
    let Ok(Ok(client)) =
        tokio::time::timeout(RESOLVE_BUDGET, lakehouse_catalog::client(state)).await
    else {
        return false;
    };
    let remaining = RESOLVE_BUDGET.saturating_sub(Instant::now().saturating_duration_since(start));
    let ident = TableIdent::new(bronze_ns, table_name.to_owned());
    matches!(
        tokio::time::timeout(remaining, rest::load_table_summary(&client, &ident)).await,
        Ok(Ok(_))
    )
}

async fn resolve_slug_in_lakekeeper(state: &AppState, slug: &str) -> Option<String> {
    let bronze_ns = NamespaceIdent::from_strs([BRONZE_NAMESPACE]).ok()?;
    let start = Instant::now();
    let client = match tokio::time::timeout(RESOLVE_BUDGET, lakehouse_catalog::client(state)).await
    {
        Ok(Ok(client)) => client,
        Ok(Err(err)) => {
            tracing::warn!(
                ?err,
                slug,
                "bronze resolve: could not connect to Lakekeeper"
            );
            return None;
        }
        Err(_elapsed) => {
            tracing::warn!(slug, "bronze resolve: connecting to Lakekeeper timed out");
            return None;
        }
    };

    let candidate = slug.replace('-', "_");
    let remaining = RESOLVE_BUDGET.saturating_sub(Instant::now().saturating_duration_since(start));
    let ident = TableIdent::new(bronze_ns.clone(), candidate.clone());
    match tokio::time::timeout(remaining, rest::load_table_summary(&client, &ident)).await {
        Ok(Ok(_)) => return Some(candidate),
        Ok(Err(RestError::NotFound)) => {}
        Ok(Err(err)) => {
            tracing::warn!(?err, slug, "bronze resolve: Lakekeeper table lookup failed");
            return None;
        }
        Err(_elapsed) => {
            tracing::warn!(slug, "bronze resolve: Lakekeeper table lookup timed out");
            return None;
        }
    }

    if !slug.contains('-') {
        return None;
    }

    let remaining = RESOLVE_BUDGET.saturating_sub(Instant::now().saturating_duration_since(start));
    let idents =
        match tokio::time::timeout(remaining, rest::list_table_idents(&client, &bronze_ns)).await {
            Ok(Ok(idents)) => idents,
            Ok(Err(RestError::NotFound)) => return None,
            Ok(Err(err)) => {
                tracing::warn!(
                    ?err,
                    slug,
                    "bronze resolve: Lakekeeper bronze listing failed"
                );
                return None;
            }
            Err(_elapsed) => {
                tracing::warn!(slug, "bronze resolve: Lakekeeper bronze listing timed out");
                return None;
            }
        };

    idents
        .into_iter()
        .map(|ident| ident.name().to_owned())
        .find(|name| bronze_slug(name) == slug || name == slug)
}

async fn load_detail_within_budget(
    client: &IcebergClient,
    bronze_ns: &NamespaceIdent,
    table_name: &str,
    start: Instant,
    budget: Duration,
) -> Option<rest::TableDetail> {
    let remaining = budget.saturating_sub(Instant::now().saturating_duration_since(start));
    let ident = TableIdent::new(bronze_ns.clone(), table_name.to_owned());
    match tokio::time::timeout(remaining, rest::load_table_detail(client, &ident)).await {
        Ok(Ok(detail)) => Some(detail),
        Ok(Err(RestError::NotFound)) => None,
        Ok(Err(err)) => {
            tracing::warn!(
                ?err,
                table = table_name,
                "bronze detail: Lakekeeper load_table_detail failed"
            );
            None
        }
        Err(_elapsed) => {
            tracing::warn!(
                table = table_name,
                "bronze detail: Lakekeeper load_table_detail timed out"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::path::Path;

    use serde::Deserialize;

    use super::*;

    #[derive(Debug, Deserialize)]
    struct SlugCase {
        table_name: String,
        expected_slug: String,
    }

    /// `DATA-67`: `lakehouse-api` and `dispar_orchestrate` must agree on the
    /// canonical Bronze slug for every table name in the shared fixture.
    #[test]
    fn bronze_slug_matches_the_shared_fixture_for_every_case() {
        let fixture_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../ops/fixtures/bronze_slug_cases.json");
        let raw = std::fs::read_to_string(&fixture_path)
            .expect("ops/fixtures/bronze_slug_cases.json must exist");
        let cases: Vec<SlugCase> =
            serde_json::from_str(&raw).expect("bronze_slug_cases.json must be valid JSON");
        assert!(
            !cases.is_empty(),
            "bronze_slug_cases.json must contain at least one test case"
        );
        for case in cases {
            assert_eq!(
                bronze_slug(&case.table_name),
                case.expected_slug,
                "slug mismatch for table {:?}",
                case.table_name
            );
        }
    }

    #[test]
    fn unregistered_bronze_tables_keeps_only_tables_missing_from_bronze_meta() {
        let lakekeeper = vec![
            "alpha_raw".to_owned(),
            "orders".to_owned(),
            "upload_2026_q1".to_owned(),
        ];
        let registered_tables: HashSet<&str> = ["orders"].into_iter().collect();
        let registered_slugs: HashSet<&str> = ["ds_orders"].into_iter().collect();

        let extra = unregistered_bronze_tables(&lakekeeper, &registered_tables, &registered_slugs);
        assert_eq!(
            extra,
            vec![
                ("alpha-raw".to_owned(), "alpha_raw".to_owned()),
                ("upload-2026-q1".to_owned(), "upload_2026_q1".to_owned()),
            ]
        );
    }

    #[test]
    fn unregistered_bronze_tables_deduplicates_against_registered_slugs() {
        let lakekeeper = vec!["daily_sales".to_owned()];
        let registered_tables: HashSet<&str> = HashSet::new();
        let registered_slugs: HashSet<&str> = ["daily-sales"].into_iter().collect();

        let extra = unregistered_bronze_tables(&lakekeeper, &registered_tables, &registered_slugs);
        assert_eq!(extra, Vec::<(String, String)>::new());
    }

    #[tokio::test(start_paused = true)]
    async fn list_bronze_tables_degrades_to_partial_when_connect_times_out() {
        let bronze_ns = NamespaceIdent::from_strs([BRONZE_NAMESPACE]).unwrap();
        let inventory = list_bronze_tables_with(Duration::from_millis(50), &bronze_ns, || {
            std::future::pending::<Result<Arc<IcebergClient>, CatalogAccessError>>()
        })
        .await;
        assert_eq!(inventory.status, BronzeListingStatus::Partial);
        assert_eq!(inventory.tables, Vec::<String>::new());
    }

    #[tokio::test]
    async fn list_bronze_tables_degrades_to_partial_when_connect_fails() {
        let bronze_ns = NamespaceIdent::from_strs([BRONZE_NAMESPACE]).unwrap();
        let inventory = list_bronze_tables_with(Duration::from_millis(50), &bronze_ns, || async {
            Err(CatalogAccessError::Token(ApiError::Unavailable(
                "lakekeeper token missing".to_owned(),
            )))
        })
        .await;
        assert_eq!(inventory.status, BronzeListingStatus::Partial);
        assert_eq!(inventory.tables, Vec::<String>::new());
    }

    #[test]
    fn format_epoch_ms_rfc3339_formats_utc_seconds() {
        assert_eq!(
            format_epoch_ms_rfc3339(1_700_000_000_000),
            Some("2023-11-14T22:13:20Z".to_owned())
        );
    }

    #[test]
    fn query_sql_ident_uses_configured_db_or_default_and_rejects_unsafe_names() {
        assert_eq!(
            query_sql_ident(None, "orders_2026"),
            Some("icecat_api.`bronze.orders_2026`".to_owned())
        );
        let custom = Ident::new("custom_icecat").unwrap();
        assert_eq!(
            query_sql_ident(Some(&custom), "sales-2026_q1"),
            Some("custom_icecat.`bronze.sales-2026_q1`".to_owned())
        );
        assert_eq!(query_sql_ident(None, ""), None);
        assert_eq!(query_sql_ident(None, "bad`table"), None);
        assert_eq!(query_sql_ident(None, "bad\ntable"), None);
    }
}
