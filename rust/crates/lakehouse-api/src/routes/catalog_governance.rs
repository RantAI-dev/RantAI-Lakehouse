//! What governs a catalog asset: the policies bound to its tables and the
//! quality checks that name it, for the Access and Quality tabs of its
//! detail page (`catalog::detail`); and how fresh it is expected to be,
//! for the catalog list and the detail page alike.
//!
//! An asset goes by more than one name. A policy binds a qualified table
//! (`bronze.orders`, `silver.orders`); a quality rule's `asset` is whatever
//! its author typed, and an observed verdict's `tabel` is whatever the job
//! that wrote it uses. So both lookups take the list of names the caller
//! knows the asset by, and match any of them, ignoring case — the same
//! comparison `policy_engine` makes when it enforces.
//!
//! It also answers who uses the asset: the saved queries and dashboards
//! whose SQL reads it ([`dependents`]) and the queries run against it in
//! the last 30 days ([`usage`]). Nothing records which tables a query
//! touched, so both parse the SQL itself with the same table resolver the
//! policy rewrite uses, and count a query only when it really reads the
//! table — not when the name merely appears in it.
//!
//! No lookup here can fail the detail page: a store or `ClickHouse` error
//! is logged and reads as "none", like the sample and the parts stats.

use std::collections::{HashMap, HashSet};

use axum::http::HeaderMap;
use lakehouse_auth::Principal;
use lakehouse_store::PgPool;
use lakehouse_store::audit::AuditScope;
use lakehouse_store::governance::{self as store, ClassificationRule, Policy, QualityRule};
use lakehouse_store::queries::HistoryMention;
use serde_json::{Map, Value, json};
use sqlparser::dialect::{ClickHouseDialect, GenericDialect};

use crate::policy_engine::PolicyCondition;
use crate::routes::dashboard_access::viewer_for;
use crate::routes::governance::observed_quality;
use crate::routes::quality::{LatestRun, latest_runs, threshold_hint};
use crate::state::AppState;

/// Who may see a policy's roles and row filter. Anyone with `catalog:read`
/// learns that a policy exists and what it masks for them — they see the
/// `***` anyway — but who else it targets, and the predicate that hides
/// rows, are the policy's own content.
const POLICY_READ: &str = "policy:read";

/// Seconds in a day, the unit refresh frequencies are stated in.
const DAY_SECONDS: i64 = 86_400;

/// The age beyond which a dataset the registry says is refreshed
/// `frekuensi` is late — `None` for a frequency this does not know, which
/// then gets no verdict at all rather than a guessed one.
///
/// The registry states a cadence ("harian"), not a deadline, so the target
/// is one and a half intervals: a daily load that ran yesterday morning
/// and runs tonight is still daily. An authored SLA ([`sla_target_seconds`])
/// is a deadline, and is used as written.
pub(crate) fn frequency_target_seconds(frekuensi: &str) -> Option<i64> {
    let days = match frekuensi.trim().to_lowercase().as_str() {
        "harian" | "daily" => 1,
        "mingguan" | "weekly" => 7,
        "bulanan" | "monthly" => 31,
        "triwulanan" | "kuartalan" | "quarterly" => 92,
        "tahunan" | "yearly" | "annual" => 366,
        _ => return None,
    };
    Some(days * DAY_SECONDS * 3 / 2)
}

/// Every authored freshness SLA as `lower-cased table key → seconds`, for
/// the catalog list. A store failure is logged and reads as "none": the
/// list then falls back to registry frequencies, it does not fail.
pub(crate) async fn sla_targets(state: &AppState) -> HashMap<String, i64> {
    let Some(pg) = state.pg.as_deref() else {
        return HashMap::new();
    };
    match store::list_dataset_sla(pg).await {
        Ok(rows) => rows
            .into_iter()
            .map(|sla| {
                (
                    sla.table_name.to_lowercase(),
                    i64::from(sla.expected_interval_minutes) * 60,
                )
            })
            .collect(),
        Err(err) => {
            tracing::warn!(?err, "catalog: freshness SLAs unavailable");
            HashMap::new()
        }
    }
}

/// The authored freshness SLA for one table key (`bronze.orders`), in
/// seconds, when there is one.
pub(crate) async fn sla_target_seconds(state: &AppState, table_key: &str) -> Option<i64> {
    sla_targets(state)
        .await
        .get(&table_key.to_lowercase())
        .copied()
}

/// Whether `sql` reads one of `tables` (qualified keys, e.g.
/// `silver.orders`). Parsed as `ClickHouse` first, then generically for
/// the Trino form Query Studio also runs; SQL neither can parse reads
/// nothing as far as this can prove, and is left out.
fn reads_any(sql: &str, tables: &[String]) -> bool {
    let lower = sql.to_lowercase();
    // The parse is the expensive part: skip it when no table's own name
    // even appears in the text.
    if !tables
        .iter()
        .any(|t| lower.contains(&bare_name(t).to_lowercase()))
    {
        return false;
    }
    referenced(sql).is_some_and(|names| names.iter().any(|name| is_one_of(name, tables)))
}

/// The tables `sql` reads, as `schema.table` keys: parsed as `ClickHouse`
/// first, then generically. `None` when neither parses. The one parser
/// path of [`reads_any`] and [`use_counts`].
fn referenced(sql: &str) -> Option<Vec<String>> {
    crate::sql_rewrite::referenced_tables(sql, &ClickHouseDialect {})
        .or_else(|| crate::sql_rewrite::referenced_tables(sql, &GenericDialect {}))
}

/// Which table key (lower-cased, as [`referenced`] gives it) stands for
/// which catalog asset id, for [`use_counts`]. Three id shapes exist: a
/// Bronze asset is its slug and is read as `bronze.<registry table>`
/// (`bronze_pairs` are the `(slug, table_name)` rows of the registry), and
/// a Silver or Gold asset is its own `silver.<name>` / `serving.<name>`
/// id. `DATA-11` D4.
///
/// `DATA-11` review `SHOULD-FIX 2`: the asset page counts a dataset's
/// queries under `bronze.<table>` and under the key of the table its page
/// reads (`ReadSource::policy_key`), which is `silver.<table>` where the
/// deployment has no Iceberg query database. `silver_fallback` is true then
/// (`Config::iceberg_query_db` unset) and a dataset also owns
/// `silver.<table>`, unless a listed asset has that id itself.
pub(crate) fn use_keys(
    asset_ids: &[String],
    bronze_pairs: &[(String, String)],
    silver_fallback: bool,
) -> HashMap<String, String> {
    let table_of: HashMap<&str, &str> = bronze_pairs
        .iter()
        .map(|(slug, table)| (slug.as_str(), table.as_str()))
        .collect();
    let mut keys: HashMap<String, String> = asset_ids
        .iter()
        .filter_map(|id| match table_of.get(id.as_str()) {
            Some(table) if !table.is_empty() => Some((format!("bronze.{table}"), id.clone())),
            // A Bronze row with no registry table has no key SQL could name.
            None if id.contains('.') => Some((id.to_lowercase(), id.clone())),
            Some(_) | None => None,
        })
        .map(|(key, id)| (key.to_lowercase(), id))
        .collect();
    if silver_fallback {
        // Second pass, so a listed Silver asset keeps its own key.
        for id in asset_ids {
            if let Some(table) = table_of.get(id.as_str()).filter(|t| !t.is_empty()) {
                keys.entry(format!("silver.{table}").to_lowercase())
                    .or_insert_with(|| id.clone());
            }
        }
    }
    keys
}

/// How many of `sqls` read each asset, by asset id: a query that reads two
/// assets counts for both, and for one asset once however many times it
/// names it. SQL that does not parse counts for none (nothing can be shown
/// to read it), as in [`reads_any`]. `keys` is [`use_keys`]. `DATA-11` D4.
pub(crate) fn use_counts(sqls: &[String], keys: &HashMap<String, String>) -> HashMap<String, u32> {
    let mut counts: HashMap<String, u32> = HashMap::new();
    for sql in sqls {
        let Some(names) = referenced(sql) else {
            continue;
        };
        let ids: std::collections::HashSet<&String> =
            names.iter().filter_map(|name| keys.get(name)).collect();
        for id in ids {
            *counts.entry(id.clone()).or_insert(0) += 1;
        }
    }
    counts
}

/// `orders` of `silver.orders`: what a table's key ends in.
fn bare_name(table_key: &str) -> &str {
    table_key.rsplit('.').next().unwrap_or(table_key)
}

/// What reads the asset besides pipelines (those come from the lineage
/// graph): saved queries, and dashboards with a chart on it — one entry
/// per dashboard, however many of its charts read the table. Each kind is
/// listed only to a caller who may open it (`query:read`,
/// `dashboard:read`).
pub(crate) async fn dependents(
    state: &AppState,
    principal: &Principal,
    headers: &HeaderMap,
    tables: &[String],
) -> Vec<Value> {
    let mut out = Vec::new();
    if principal.has("query:read")
        && let Some(pg) = state.pg.as_deref()
    {
        // `SEC-20`: the saved queries listed here are the caller's
        // tenant's, and the rows that belong to no tenant when that
        // tenant owns the shared catalog. `SEC-54` review fix: the
        // detail route DOES receive `X-Tenant`, so pass the real
        // headers to the same scope resolver every other reader uses —
        // a multi-tenant caller's chosen tenant is not necessarily its
        // first one. A scope that cannot be resolved lists no saved
        // query — the list fails closed.
        let scope = match crate::routes::query::saved_query_scope(state, principal, headers).await {
            Ok(scope) => scope,
            Err(err) => {
                tracing::warn!(
                    ?err,
                    "catalog detail: the saved query scope could not be resolved"
                );
                lakehouse_store::queries::SavedQueryScope::None
            }
        };
        match lakehouse_store::queries::list_saved(pg, scope).await {
            Ok(saved) => out.extend(
                saved
                    .iter()
                    .filter(|q| reads_any(&q.sql, tables))
                    .map(|q| json!({ "id": q.id, "name": q.title, "kind": "saved query" })),
            ),
            Err(err) => tracing::warn!(?err, "catalog detail: saved queries unavailable"),
        }
    }
    if principal.has("dashboard:read") {
        // BI-19 part B1: through the caller's rules, so a dashboard restricted
        // to other people is not named here either. If the rules cannot be
        // read the list is left out, never shown unfiltered.
        match viewer_for(state, principal).await {
            Ok(viewer) => out.extend(dashboard_dependents(state, tables, &viewer).await),
            Err(_unreadable) => {
                tracing::warn!("catalog detail: dashboard dependents unavailable");
            }
        }
    }
    out
}

async fn dashboard_dependents(
    state: &AppState,
    tables: &[String],
    viewer: &lakehouse_bi::access::Viewer,
) -> Vec<Value> {
    let ch = &state.clickhouse;
    // BI-18 part C, part 2: a dashboard in somebody's personal space is not
    // listed as reading the table.
    let charts = match lakehouse_bi::store::list_stored_charts(ch, viewer).await {
        Ok(charts) => charts,
        Err(err) => {
            tracing::warn!(?err, "catalog detail: dashboard charts unavailable");
            return Vec::new();
        }
    };
    // Board id → how many of its charts read the asset, in first-seen order.
    let mut boards: Vec<(String, usize)> = Vec::new();
    let mut count = |board: &str| match boards.iter_mut().find(|(id, _)| id == board) {
        Some((_, n)) => *n += 1,
        None => boards.push((board.to_owned(), 1)),
    };
    for chart in charts.iter().filter(|c| reads_any(&c.spec.sql, tables)) {
        count(&chart.board);
    }
    // The default dashboard also shows the charts and KPI tiles this
    // deployment ships with (`lakehouse_bi::specs`), which are stored
    // nowhere: they read the asset as much as a saved chart does.
    let builtin = lakehouse_bi::specs::charts()
        .iter()
        .map(|c| c.sql.as_str())
        .chain(lakehouse_bi::specs::kpis().iter().map(|k| k.sql.as_str()))
        .filter(|sql| reads_any(sql, tables))
        .count();
    for _ in 0..builtin {
        count(DEFAULT_BOARD);
    }
    if boards.is_empty() {
        return Vec::new();
    }
    let names: HashMap<String, String> = match lakehouse_bi::store::list_boards(ch, viewer).await {
        Ok(list) => list.into_iter().map(|b| (b.id, b.name)).collect(),
        Err(err) => {
            tracing::warn!(?err, "catalog detail: dashboard names unavailable");
            HashMap::new()
        }
    };
    boards
        .into_iter()
        .map(|(id, charts)| {
            json!({
                "name": names.get(&id).cloned().unwrap_or_else(|| id.clone()),
                "id": id,
                "kind": "dashboard",
                "detail": format!("{charts} chart{}", if charts == 1 { "" } else { "s" }),
            })
        })
        .collect()
}

/// The board every deployment has, with no row in `console.bi_board`.
const DEFAULT_BOARD: &str = "default";

/// The window the asset page's [`usage`] looks back over (`DATA-15` F2,
/// the spec's "30 days").
pub(crate) const ASSET_USAGE_DAYS: i32 = 30;
/// The window the search ranking's [`use_by_asset`] looks back over. It
/// kept the 7 days it always had when the asset page went to 30, so
/// `DATA-11`'s ranking does not change.
pub(crate) const USE_RANKING_DAYS: i32 = 7;
/// How many of the caller's own recent queries [`usage`] returns.
const RECENT_QUERIES: usize = 5;
/// Rows in each of the frequent-users / frequent-queries / joined-tables
/// lists.
const TOP_LIST: usize = 10;
/// Rows in the column-popularity list.
const TOP_COLUMNS: usize = 20;
/// What a person is called when their row is gone or their name is blank (`DATA-52`,
/// QA `LH-DATA-12-01` F3, `TC-1730`): one label, and one row, for every such person.
/// The id is never shown: it is not a name.
const UNKNOWN_USER: &str = "Unknown user";

/// The `n` biggest entries of `counts`, biggest first; equal counts are
/// ordered by `tie` so the list does not shuffle between requests.
fn top<K: Clone, T: Ord>(
    counts: &HashMap<K, u32>,
    n: usize,
    tie: impl Fn(&K) -> T,
) -> Vec<(K, u32)> {
    let mut all: Vec<(K, u32)> = counts.iter().map(|(k, c)| (k.clone(), *c)).collect();
    all.sort_by(|(ka, ca), (kb, cb)| cb.cmp(ca).then_with(|| tie(ka).cmp(&tie(kb))));
    all.truncate(n);
    all
}

/// A history row that really reads the asset, with every table it reads.
type Read<'a> = (&'a HistoryMention, Vec<String>);

/// Who ran a query, for the `users` count: the user id where the history has one,
/// else the name. A count of distinct ids, so a person is counted once over every
/// spelling of their name.
fn person_key(m: &HistoryMention) -> String {
    m.owner_id
        .map_or_else(|| m.user_name.clone(), |id| id.to_string())
}

/// The person a history row belongs to, if it names an id: `owner_id`, else a
/// `user_name` that is one (`DATA-52`: rows older than the ids hold a name, and the
/// id is what `X-Trino-User` is derived from, so it is what a row of a person is).
fn person_id(m: &HistoryMention) -> Option<uuid::Uuid> {
    m.owner_id
        .or_else(|| uuid::Uuid::parse_str(m.user_name.trim()).ok())
}

/// The row key and the name shown for a person (`DATA-52`): an id with a name is
/// shown by it; an id with no user, or with a blank name, is [`UNKNOWN_USER`] and all
/// such people share one row; a `user_name` that is not an id is shown as stored.
fn person(m: &HistoryMention, names: &HashMap<uuid::Uuid, String>) -> (String, String) {
    match person_id(m) {
        Some(id) => match names.get(&id) {
            Some(name) => (id.to_string(), name.clone()),
            None => (UNKNOWN_USER.to_owned(), UNKNOWN_USER.to_owned()),
        },
        None => (m.user_name.clone(), m.user_name.clone()),
    }
}

/// Queries per person, most active first, by the names of the people who ran them
/// (`DATA-15` F2, renamed `DATA-52`).
fn frequent_users(reads: &[Read<'_>], names: &HashMap<uuid::Uuid, String>) -> Vec<Value> {
    let mut by_person: HashMap<String, u32> = HashMap::new();
    let mut name_of: HashMap<String, String> = HashMap::new();
    for (m, _) in reads {
        let (key, name) = person(m, names);
        *by_person.entry(key.clone()).or_insert(0) += 1;
        name_of.entry(key).or_insert(name);
    }
    top(&by_person, TOP_LIST, |k| name_of[k].clone())
        .into_iter()
        .map(|(key, queries)| json!({ "name": name_of[&key], "queries": queries }))
        .collect()
}

/// Runs per literal-free form, and how many reads could not be given one
/// (`DATA-15` F2). Rows are newest first, so the first `at` kept for a form
/// is its latest run.
// PR #106 review R1 BLOCKER 6
fn frequent_queries(reads: &[Read<'_>], known: &HashSet<String>) -> (Vec<Value>, u32) {
    let mut by_form: HashMap<String, (u32, String)> = HashMap::new();
    let mut unparsed = 0_u32;
    for (m, names) in reads {
        if m.status != "completed" {
            continue;
        }
        let mut stmt_known = known.clone();
        for name in names {
            stmt_known.insert(name.to_ascii_lowercase());
            stmt_known.insert(bare_name(name).to_ascii_lowercase());
            for part in name.split('.') {
                stmt_known.insert(part.to_ascii_lowercase());
            }
        }
        if crate::sql_rewrite::has_unknown_quoted_identifier(&m.sql, &stmt_known) {
            continue;
        }
        let form = crate::sql_rewrite::literal_free_form(&m.sql, &ClickHouseDialect {})
            .or_else(|| crate::sql_rewrite::literal_free_form(&m.sql, &GenericDialect {}));
        match form {
            Some(form) => by_form.entry(form).or_insert((0, m.at.clone())).0 += 1,
            None => unparsed += 1,
        }
    }
    let counts: HashMap<String, u32> = by_form.iter().map(|(f, (n, _))| (f.clone(), *n)).collect();
    let list = top(&counts, TOP_LIST, Clone::clone)
        .into_iter()
        .map(|(sql, runs)| json!({ "sql": sql, "runs": runs, "lastAt": by_form[&sql].1 }))
        .collect();
    (list, unparsed)
}

/// The other tables read in the same statement as the asset, once per
/// statement however often it names them; `assetId` is filled in by
/// [`usage`] (`DATA-15` F2).
fn joined_tables(reads: &[Read<'_>], tables: &[String]) -> Vec<Value> {
    let mut joined: HashMap<String, u32> = HashMap::new();
    for (_, names) in reads {
        for name in names.iter().filter(|n| !is_one_of(n, tables)) {
            *joined.entry(name.clone()).or_insert(0) += 1;
        }
    }
    top(&joined, TOP_LIST, Clone::clone)
        .into_iter()
        .map(|(table, queries)| json!({ "table": table, "assetId": Value::Null, "queries": queries }))
        .collect()
}

/// Statements that read this table alone count each of its `columns` they
/// name once; the second value is how many statements were left out for
/// reading several tables (`DATA-15` F2).
fn column_popularity(
    reads: &[Read<'_>],
    tables: &[String],
    columns: &[String],
) -> (Vec<Value>, u32) {
    let real: HashMap<String, &String> = columns.iter().map(|c| (c.to_lowercase(), c)).collect();
    let mut by_column: HashMap<String, u32> = HashMap::new();
    let mut skipped = 0_u32;
    for (m, names) in reads {
        if !names.iter().all(|n| is_one_of(n, tables)) {
            skipped += 1;
            continue;
        }
        let used = crate::sql_rewrite::identifiers_used(&m.sql, &ClickHouseDialect {})
            .or_else(|| crate::sql_rewrite::identifiers_used(&m.sql, &GenericDialect {}));
        for ident in used.iter().flatten() {
            if let Some(column) = real.get(ident) {
                *by_column.entry((*column).clone()).or_insert(0) += 1;
            }
        }
    }
    let list = top(&by_column, TOP_COLUMNS, Clone::clone)
        .into_iter()
        .map(|(name, queries)| json!({ "name": name, "queries": queries }))
        .collect();
    (list, skipped)
}

/// The asset page's `usage` (queries, distinct people, average latency,
/// frequent users, frequent queries, joined tables and column popularity,
/// over [`ASSET_USAGE_DAYS`] days) and `recentQueries`, from the rows that
/// really read one of `tables`.
///
/// The counts cover everyone's queries; the query text does not. SQL can
/// carry literals — a customer id, a name — so `recentQueries` lists only
/// the caller's own, and `frequentQueries` lists everyone's only in its
/// literal-free form (`sql_rewrite::literal_free_form`), grouped by that
/// form. A query that does not parse is left out of `frequentQueries` and
/// counted in `unparsed`: showing its text raw would be the leak the form
/// exists to prevent. Latency averages completed runs only: a query that
/// failed or was blocked took no time to answer.
///
/// `columns` are the table's column names. A column is counted only from
/// statements that read this table and nothing else: in a join, a bare
/// column name cannot be assigned to one of the tables, so those statements
/// are left out of `columns` and counted in `columnsNote`. The
/// `assetId` of each joined table is filled in by [`usage`], which can
/// look the catalog up; here it is `null`.
///
/// `truncated` is true when the history read came back full, so older
/// queries of the window are not in the figures (`basedOn` says how many
/// rows were read).
fn summarize_usage(
    mentions: &[HistoryMention],
    tables: &[String],
    columns: &[String],
    caller: uuid::Uuid,
    truncated: bool,
    names: &HashMap<uuid::Uuid, String>,
) -> (Value, Vec<Value>) {
    // Each mention that really reads one of `tables`, with every table it
    // reads. The parse is the expensive part: skip it when no table's own
    // name even appears in the text.
    let reads: Vec<Read<'_>> = mentions
        .iter()
        .filter_map(|m| {
            let lower = m.sql.to_lowercase();
            if !tables
                .iter()
                .any(|t| lower.contains(&bare_name(t).to_lowercase()))
            {
                return None;
            }
            let names = referenced(&m.sql)?;
            names
                .iter()
                .any(|name| is_one_of(name, tables))
                .then_some((m, names))
        })
        .collect();
    let people: std::collections::HashSet<String> =
        reads.iter().map(|(m, _)| person_key(m)).collect();
    let completed: Vec<i64> = reads
        .iter()
        .filter(|(m, _)| m.status == "completed")
        .map(|(m, _)| m.duration_ms)
        .collect();
    let avg_ms = if completed.is_empty() {
        0
    } else {
        completed.iter().sum::<i64>() / i64::try_from(completed.len()).unwrap_or(1)
    };

    let mut known: HashSet<String> = HashSet::new();
    for t in tables {
        known.insert(t.to_ascii_lowercase());
        known.insert(bare_name(t).to_ascii_lowercase());
        for part in t.split('.') {
            known.insert(part.to_ascii_lowercase());
        }
    }
    for col in columns {
        known.insert(col.to_ascii_lowercase());
    }

    let frequent_users = frequent_users(&reads, names);
    // PR #106 review R1 BLOCKER 6
    let (frequent_queries, unparsed) = frequent_queries(&reads, &known);
    let joined_tables = joined_tables(&reads, tables);
    let (column_list, skipped) = column_popularity(&reads, tables, columns);
    let columns_note = format!(
        "Counted from the queries that read only this table. {skipped} quer{} that read several \
         tables are not counted, because a column name in a join cannot be assigned to one of \
         them. A name used as an alias counts as the column it shares a name with.",
        if skipped == 1 { "y" } else { "ies" }
    );

    let usage = json!({
        "days": ASSET_USAGE_DAYS,
        "queries": reads.len(),
        "users": people.len(),
        "avgLatencyMs": avg_ms,
        "basedOn": mentions.len(),
        "truncated": truncated,
        "frequentUsers": frequent_users,
        "frequentQueries": frequent_queries,
        "unparsed": unparsed,
        "joinedTables": joined_tables,
        "columns": column_list,
        "columnsNote": columns_note,
    });
    let recent = reads
        .iter()
        .map(|(m, _)| *m)
        .filter(|m| m.owner_id == Some(caller))
        .take(RECENT_QUERIES)
        .map(|m| {
            json!({
                "id": m.id,
                "sql": m.sql,
                "user": person(m, names).1,
                "at": m.at,
                "status": m.status,
                "auditEventId": m.audit_event_id,
            })
        })
        .collect();
    (usage, recent)
}

/// The catalog asset id of each table key in `keys` that is one, lower-cased
/// key to id (`DATA-15` F2, "tables joined with it" link to their pages).
/// A `silver.`/`serving.` table is its own asset, found in
/// `system.tables` so the id has the table's real case; a `bronze.<table>`
/// is the dataset whose registry row names that table. Both are one read
/// each; a failed read gives no ids (the table is listed without a link),
/// never an error.
async fn asset_ids_of(state: &AppState, keys: &[String]) -> HashMap<String, String> {
    use crate::routes::support::str_col;
    use lakehouse_core::ident::SqlLiteral;

    let literals = |parts: Vec<String>| {
        parts
            .iter()
            .map(|p| SqlLiteral::from(p.as_str()).to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut out = HashMap::new();
    let served: Vec<String> = keys
        .iter()
        .filter(|k| k.starts_with("silver.") || k.starts_with("serving."))
        .map(|k| k.to_lowercase())
        .collect();
    if !served.is_empty() {
        let sql = format!(
            "SELECT database, name FROM system.tables WHERE database IN ('silver','serving') \
             AND lower(concat(database, '.', name)) IN ({})",
            literals(served)
        );
        match state.clickhouse.rows(&sql, None).await {
            Ok(rows) => {
                for row in &rows {
                    let id = format!("{}.{}", str_col(row, "database"), str_col(row, "name"));
                    out.insert(id.to_lowercase(), id);
                }
            }
            Err(err) => tracing::warn!(?err, "catalog usage: joined tables not resolved"),
        }
    }
    let bronze: Vec<String> = keys
        .iter()
        .filter_map(|k| k.strip_prefix("bronze."))
        .map(str::to_lowercase)
        .collect();
    if !bronze.is_empty() {
        let list = literals(bronze);
        let sql = format!(
            "SELECT slug, table_name FROM lake.`bronze_meta.dataset_sync` \
               WHERE lower(table_name) IN ({list}) \
             UNION ALL SELECT slug, table_name FROM lake.`bronze_meta_sec.dataset_sync` \
               WHERE lower(table_name) IN ({list})"
        );
        match state.clickhouse.rows(&sql, None).await {
            Ok(rows) => {
                for row in &rows {
                    out.insert(
                        format!("bronze.{}", str_col(row, "table_name")).to_lowercase(),
                        str_col(row, "slug").to_owned(),
                    );
                }
            }
            Err(err) => tracing::warn!(?err, "catalog usage: joined datasets not resolved"),
        }
    }
    out
}

/// The display name of every person a history read mentions (`DATA-52`), one read
/// for all of them (`lakehouse_store::dashboard_access::user_names_in_tenants`).
/// Names that are blank are left out, so such a person is [`UNKNOWN_USER`], and
/// so is every id of a person who shares no tenant with the caller.
///
/// Review round 1 R1: a name is resolved only for a person who shares a tenant
/// with the caller. The history the usage is built from has no tenant column,
/// so it can mention a person of another tenant (a refused statement is
/// recorded with `owner_id`, `routes/query.rs`), and a member of this tenant
/// must not be shown that person's name.
///
/// Review round 1 R3: a service token's queries are recorded with its
/// `service_identity.id`, which is in no `app_user` row, so a second read
/// (`dashboard_access::service_names`) answers for the ids the first one left
/// out: a live service identity is shown by its own name, never merged into the
/// row of deleted people. `service_identity` has no tenant column, so there is
/// no tenant to narrow that read by; a service credential belongs to the
/// deployment, not to a tenant.
///
/// No `Result`: a failed lookup logs a warning and answers names for the caller
/// only. The names are decoration, and a lookup that fails must not turn the page's
/// usage into "not measured".
async fn people_names(
    pg: &PgPool,
    mentions: &[HistoryMention],
    caller: &Principal,
) -> HashMap<uuid::Uuid, String> {
    let ids: Vec<uuid::Uuid> = mentions
        .iter()
        .filter_map(person_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let mut names: HashMap<uuid::Uuid, String> = if ids.is_empty() {
        HashMap::new()
    } else {
        match lakehouse_store::dashboard_access::user_names_in_tenants(pg, &ids, &caller.tenant_ids)
            .await
        {
            Ok(rows) => rows
                .into_iter()
                .filter(|(_, name, _)| !name.trim().is_empty())
                .map(|(id, name, _)| (id, name))
                .collect(),
            Err(err) => {
                tracing::warn!(?err, "catalog usage: user names unavailable");
                HashMap::new()
            }
        }
    };
    let rest: Vec<uuid::Uuid> = ids
        .iter()
        .filter(|id| !names.contains_key(id))
        .copied()
        .collect();
    if !rest.is_empty() {
        match lakehouse_store::dashboard_access::service_names(pg, &rest).await {
            Ok(rows) => {
                for (id, name) in rows {
                    if !name.trim().is_empty() {
                        names.insert(id, name);
                    }
                }
            }
            Err(err) => tracing::warn!(?err, "catalog usage: service names unavailable"),
        }
    }
    // The caller is always named: their own name is the one this server holds without
    // a read, and it keeps their own row readable when the lookup above failed. A blank
    // name is not inserted, so that person is "Unknown user" like anyone else with none.
    if !names.contains_key(&caller.id.uuid()) && !caller.display_name.trim().is_empty() {
        names.insert(caller.id.uuid(), caller.display_name.clone());
    }
    names
}

/// [`summarize_usage`] over the query history. `usage` is `null` — "not
/// measured" — only when the history cannot be read at all; a table nobody
/// queried this month is a measured zero.
pub(crate) async fn usage(
    state: &AppState,
    principal: &Principal,
    tables: &[String],
    columns: &[String],
) -> (Value, Vec<Value>) {
    let Some(pg) = state.pg.as_deref() else {
        return (Value::Null, Vec::new());
    };
    let needles: Vec<String> = tables.iter().map(|t| bare_name(t).to_owned()).collect();
    match lakehouse_store::queries::history_mentioning(pg, ASSET_USAGE_DAYS, &needles).await {
        Ok(mentions) => {
            let truncated = i64::try_from(mentions.len())
                .is_ok_and(|n| n >= lakehouse_store::queries::HISTORY_MENTION_LIMIT);
            let names = people_names(pg, &mentions, principal).await;
            let (mut usage, recent) = summarize_usage(
                &mentions,
                tables,
                columns,
                principal.id.uuid(),
                truncated,
                &names,
            );
            let keys: Vec<String> = usage["joinedTables"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| t["table"].as_str().map(str::to_owned))
                .collect();
            if !keys.is_empty() {
                let ids = asset_ids_of(state, &keys).await;
                if let Some(list) = usage["joinedTables"].as_array_mut() {
                    for entry in list {
                        let id = entry["table"]
                            .as_str()
                            .and_then(|t| ids.get(&t.to_lowercase()));
                        if let Some(id) = id {
                            entry["assetId"] = json!(id);
                        }
                    }
                }
            }
            (usage, recent)
        }
        Err(err) => {
            tracing::warn!(?err, "catalog detail: query history unavailable");
            (Value::Null, Vec::new())
        }
    }
}

/// How many of the newest queries the catalog's use ranking reads
/// (`DATA-11` D4). A busier deployment under-counts its oldest queries of
/// the window, which only softens the tie-break; it never changes which
/// assets match.
const USE_RANKING_ROWS: i64 = 5000;

/// Queries per asset id over the last [`USE_RANKING_DAYS`] days, for the search
/// copy's tie-break. Without Postgres, or when the history cannot be read,
/// every count is 0 and a warning is logged: ranking is then by relevance
/// alone, not an error (`DATA-11` D4).
pub(crate) async fn use_by_asset(
    state: &AppState,
    asset_ids: &[String],
    bronze_pairs: &[(String, String)],
) -> HashMap<String, u32> {
    let Some(pg) = state.pg.as_deref() else {
        return HashMap::new();
    };
    match lakehouse_store::queries::history_recent(pg, USE_RANKING_DAYS, USE_RANKING_ROWS).await {
        Ok(sqls) => use_counts(
            &sqls,
            &use_keys(
                asset_ids,
                bronze_pairs,
                state.config.iceberg_query_db.is_none(),
            ),
        ),
        Err(err) => {
            tracing::warn!(
                ?err,
                "catalog search: query history unavailable; ranking without use"
            );
            HashMap::new()
        }
    }
}

/// How many audit events an asset's Change history shows.
const CHANGE_HISTORY_LIMIT: i64 = 50;

/// The history line of a certified / deprecated mark action (`DATA-12` F6).
/// The note's text is not in it: the history says that a mark was set, not
/// what the person wrote.
fn mark_summary<'a>(action: &str, arg: impl Fn(&str) -> Option<&'a str>) -> String {
    match action {
        "catalog.certify" => "Marked certified".to_owned(),
        "catalog.deprecate" => arg("replacementAssetId").map_or_else(
            || "Marked deprecated".to_owned(),
            |replacement| format!("Marked deprecated: use {replacement}"),
        ),
        _ => match arg("was") {
            Some(was @ ("certified" | "deprecated")) => format!("Removed the {was} mark"),
            _ => "Removed the certified / deprecated mark".to_owned(),
        },
    }
}

/// The history line of a grant or revoke made from the asset's page
/// (`DATA-15` F3): the permission, the grantee, and for a grant the day it
/// ends (the day, not the instant). The actor is the entry's own `actor`, so
/// the history names both people.
pub(super) fn grant_summary<'a>(action: &str, arg: impl Fn(&str) -> Option<&'a str>) -> String {
    let permission = arg("permission").unwrap_or("a permission");
    let grantee = arg("grantee").unwrap_or("a user");
    if action == "catalog.grant" {
        let until = arg("expiresAt").map_or("its expiry", |at| at.get(..10).unwrap_or(at));
        format!("Granted {permission} to {grantee} until {until}")
    } else {
        format!("Revoked {permission} from {grantee}")
    }
}

// PR #106 review R1 SHOULD-FIX DATA-12 3: format governedTags as "governed tags"
fn annotate_summary(args: &Value) -> String {
    let fields: Vec<&str> = args
        .get("fields")
        .and_then(Value::as_array)
        .map(|f| {
            f.iter()
                .filter_map(Value::as_str)
                .map(|name| match name {
                    "governedTags" => "governed tags",
                    other => other,
                })
                .collect()
        })
        .unwrap_or_default();
    if fields.is_empty() {
        "Edited the asset's details".to_owned()
    } else {
        format!("Edited {}", fields.join(", "))
    }
}

/// One audit event about a catalog asset, as a `changeHistory` entry: who,
/// when, and one line saying what they did.
fn change_entry(event: &lakehouse_store::audit::AuditEvent) -> Value {
    let arg = |key: &str| event.args.get(key).and_then(Value::as_str);
    let summary = match event.action.as_str() {
        "catalog.annotate" => annotate_summary(&event.args),
        "catalog.access_request" => arg("permission").map_or_else(
            || "Requested access".to_owned(),
            |permission| format!("Requested {permission}"),
        ),
        "catalog.classify" => format!(
            "Classified {} as {}",
            arg("column").map_or_else(|| "the asset".to_owned(), |c| format!("column {c}")),
            arg("classification").unwrap_or("unspecified"),
        ),
        "catalog.declassify" => format!(
            "Removed the classification of {} ({})",
            arg("column").map_or_else(|| "the asset".to_owned(), |c| format!("column {c}")),
            arg("classification").unwrap_or("unspecified"),
        ),
        "catalog.certify" | "catalog.deprecate" | "catalog.uncertify" => {
            mark_summary(event.action.as_str(), arg)
        }
        "catalog.grant" | "catalog.revoke" => grant_summary(event.action.as_str(), arg),
        "catalog.sla_remove" => "Removed the freshness target".to_owned(),
        "catalog.sla_set" => event
            .args
            .get("minutes")
            .and_then(Value::as_i64)
            .map_or_else(
                || "Set a freshness target".to_owned(),
                |minutes| format!("Set the freshness target to {}", span(minutes * 60)),
            ),
        "quality.rule_create" => format!("Added quality rule {}", arg("name").unwrap_or("")),
        "quality.rule_update" => {
            // Only the parts the rewrite changed (`changed`), each with
            // what it became.
            let changed = |part: &str| {
                event
                    .args
                    .get("changed")
                    .and_then(Value::as_array)
                    .is_some_and(|c| c.iter().any(|p| p.as_str() == Some(part)))
            };
            let parts: Vec<String> = [
                ("threshold", "threshold to \""),
                ("asset", "table to "),
                ("severity", "severity to "),
            ]
            .into_iter()
            .filter(|(part, _)| changed(part))
            .filter_map(|(part, words)| {
                let value = arg(part)?;
                let quote = if part == "threshold" { "\"" } else { "" };
                Some(format!("{words}{value}{quote}"))
            })
            .collect();
            let name = arg("name").unwrap_or("");
            if parts.is_empty() {
                format!("Changed quality rule {name}")
            } else {
                format!("Changed quality rule {name}: {}", parts.join(", "))
            }
        }
        "quality.rule_delete" => format!("Deleted quality rule {}", arg("name").unwrap_or("")),
        "policy.create" => format!("Added policy {}", arg("name").unwrap_or("")),
        "policy.enforce" => format!("Enforced policy {}", arg("name").unwrap_or("")),
        "policy.suspend" => format!("Stopped enforcing policy {}", arg("name").unwrap_or("")),
        "policy.delete" => {
            let was_enforced = event.args.get("enforced").and_then(Value::as_bool) == Some(true);
            format!(
                "Deleted policy {}{}",
                arg("name").unwrap_or(""),
                if was_enforced {
                    " (it was enforced)"
                } else {
                    ""
                }
            )
        }
        other => other.to_owned(),
    };
    json!({
        "id": event.id,
        "at": event.at,
        "actor": event
            .actor_label
            .clone()
            .or_else(|| event.principal_id.clone())
            .unwrap_or_else(|| "Unknown".to_owned()),
        "summary": summary.trim_end(),
    })
}

/// What people did to a catalog asset, newest first, from the audit trail
/// (`resource_kind = "catalog"`): edits to its details, access requests,
/// and the rules, classifications, policies and freshness targets added
/// for it. `keys` is every id the asset is recorded under — its catalog
/// id, and its table keys, which is what a rule names. Loads are the
/// Snapshots list's story, not this one's.
///
/// `SEC-20` (plan 100): the history is read per tenant, so it holds the
/// rows of the caller's own organisation only.
pub(crate) async fn change_history(
    state: &AppState,
    scope: &AuditScope,
    keys: &[String],
) -> Vec<Value> {
    let Some(pg) = state.pg.as_deref() else {
        return Vec::new();
    };
    // A catalog id is recorded as written; a table key lower-cased
    // (`routes::governance::audit_table_change`). Ask for both spellings.
    let mut ids: Vec<String> = Vec::new();
    for key in keys {
        for id in [key.clone(), key.to_lowercase()] {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    match lakehouse_store::audit::list_for_resources(
        pg,
        "catalog",
        &ids,
        CHANGE_HISTORY_LIMIT,
        scope,
    )
    .await
    {
        Ok(events) => events.iter().map(change_entry).collect(),
        Err(err) => {
            tracing::warn!(?err, "catalog detail: change history unavailable");
            Vec::new()
        }
    }
}

fn is_one_of(name: &str, names: &[String]) -> bool {
    names.iter().any(|n| n.eq_ignore_ascii_case(name))
}

/// One `policySummary` entry per policy whose condition binds one of
/// `tables`. A policy with no enforceable condition (legacy prose, or
/// none) governs no particular table and is left out.
///
/// `appliesToYou` is true only for a `ready` policy that names one of
/// `roles` — exactly when `policy_engine` would enforce it on the caller.
fn summarize_policies(
    policies: &[Policy],
    tables: &[String],
    roles: &[String],
    full: bool,
) -> Vec<Value> {
    policies
        .iter()
        .filter_map(|policy| {
            let cond = PolicyCondition::parse_opt(policy.conditions.as_deref())?;
            if !is_one_of(&cond.table, tables) {
                return None;
            }
            let applies = policy.status == "ready" && cond.roles.iter().any(|r| roles.contains(r));
            let mut o = Map::new();
            o.insert("id".to_owned(), json!(policy.id));
            o.insert("name".to_owned(), json!(policy.name));
            o.insert("kind".to_owned(), json!(policy.kind));
            o.insert("effect".to_owned(), json!(policy.effect));
            o.insert("status".to_owned(), json!(policy.status));
            o.insert("table".to_owned(), json!(cond.table));
            o.insert("appliesToYou".to_owned(), json!(applies));
            if full {
                o.insert("roles".to_owned(), json!(cond.roles));
                o.insert("rowFilter".to_owned(), json!(cond.row_filter));
            }
            if full || applies {
                o.insert("mask".to_owned(), json!(cond.mask));
            }
            Some(Value::Object(o))
        })
        .collect()
}

/// The policies bound to any of `tables`, as `principal` may see them.
pub(crate) async fn policy_summary(
    state: &AppState,
    principal: &Principal,
    tables: &[String],
) -> Vec<Value> {
    let Some(pg) = state.pg.as_deref() else {
        return Vec::new();
    };
    match store::list_policies(pg).await {
        Ok(policies) => summarize_policies(
            &policies,
            tables,
            &principal.role_names,
            principal.has(POLICY_READ),
        ),
        Err(err) => {
            tracing::warn!(?err, "catalog detail: policies unavailable");
            Vec::new()
        }
    }
}

/// An authored rule as a `qualityChecks` entry: `status`, `lastRun` and
/// `value` from its latest run (`routes::quality`), all `null` for a rule
/// nobody has run; `evaluable` and, when it is not, the `hint` saying how
/// to write a threshold that is.
fn rule_check(rule: &QualityRule, run: Option<&LatestRun>) -> Value {
    let hint = threshold_hint(&rule.threshold);
    json!({
        "id": rule.id,
        "name": rule.name,
        "asset": rule.asset,
        "dimension": rule.dimension,
        "threshold": rule.threshold,
        "severity": rule.severity,
        "status": run.map(|r| r.status.as_str()),
        "lastRun": run.map(|r| r.at.as_str()),
        "value": run.map(|r| r.value.as_str()),
        "evaluable": hint.is_none(),
        "hint": hint,
        "origin": "rule",
    })
}

/// An observed verdict ([`observed_quality`]'s `QualityRule` shape) as a
/// `qualityChecks` entry. Its list-wide `q-<n>` id means nothing here, so
/// the entry is keyed by what it checks.
fn observed_check(observed: &Value) -> Value {
    let text = |key: &str| {
        observed
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
    };
    json!({
        "id": format!("{}/{}", text("asset"), text("name")),
        "name": text("name"),
        "dimension": text("dimension"),
        "threshold": text("threshold"),
        "severity": text("severity"),
        "status": text("lastStatus"),
        "lastRun": text("lastRunAt"),
        "origin": "observed",
    })
}

/// Everything quality knows, loaded once: the verdicts a quality job
/// recorded, the authored rules, and each rule's latest run. The detail
/// route asks it about one asset; the catalog list about every row, for
/// their health.
pub(crate) struct QualityIndex {
    observed: Vec<Value>,
    rules: Vec<QualityRule>,
    runs: HashMap<String, LatestRun>,
}

impl QualityIndex {
    /// Loads the index — for the assets named in `only` when given (the
    /// detail route knows which names it will ask about), for every asset
    /// otherwise. Each source that fails is logged and reads as empty.
    pub(crate) async fn load(state: &AppState, only: Option<&[String]>) -> Self {
        let observed = match observed_quality(&state.clickhouse, only).await {
            Ok(observed) => observed,
            Err(err) => {
                tracing::warn!(?err, "catalog: observed quality unavailable");
                Vec::new()
            }
        };
        let rules = match state.pg.as_deref() {
            Some(pg) => store::list_quality_rules(pg).await.unwrap_or_else(|err| {
                tracing::warn!(?err, "catalog: quality rules unavailable");
                Vec::new()
            }),
            None => Vec::new(),
        };
        let rules: Vec<QualityRule> = match only {
            Some(names) => rules
                .into_iter()
                .filter(|r| is_one_of(&r.asset, names))
                .collect(),
            None => rules,
        };
        // Only worth asking `ClickHouse` when there is a rule to have run.
        let runs = if rules.is_empty() {
            HashMap::new()
        } else {
            latest_runs(&state.clickhouse).await
        };
        Self {
            observed,
            rules,
            runs,
        }
    }

    /// Every quality check that names the asset by one of `names`:
    /// verdicts a quality job recorded first (they carry a result), then
    /// authored rules.
    pub(crate) fn checks_for(&self, names: &[String]) -> Vec<Value> {
        let about_asset = |v: &Value| {
            v.get("asset")
                .and_then(Value::as_str)
                .is_some_and(|asset| is_one_of(asset, names))
        };
        self.observed
            .iter()
            .filter(|v| about_asset(v))
            .map(observed_check)
            .chain(
                self.rules
                    .iter()
                    .filter(|r| is_one_of(&r.asset, names))
                    // DATA-14 (F2): an older run of an edited rule is history,
                    // not this rule's result.
                    .map(|r| {
                        let run = self
                            .runs
                            .get(&r.id)
                            .filter(|run| run.describes(&r.asset, &r.threshold));
                        rule_check(r, run)
                    }),
            )
            .collect()
    }
}

// ── Classification ─────────────────────────────────────────────────────

/// Classification levels, least to most restrictive.
const LEVELS: [&str; 4] = ["public", "internal", "confidential", "restricted"];

/// What an asset nobody classified is treated as — the same level
/// `GET /api/governance/classification` lists every catalog asset under.
const DEFAULT_LEVEL: &str = "internal";

fn rank(level: &str) -> usize {
    LEVELS.iter().position(|l| *l == level).unwrap_or(0)
}

/// An asset's classification, and where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Classified {
    /// The asset's level: its own rule's, raised to its most restrictive
    /// column's.
    pub(crate) level: String,
    /// `false` when no rule names the asset and the level is the default.
    pub(crate) from_rule: bool,
    /// `(column, level)` for each column a rule classifies.
    pub(crate) columns: Vec<(String, String)>,
    /// The rules behind the above — the asset's own first, then one per
    /// column — as `(rule id, column, level)`: what removing a
    /// classification removes.
    pub(crate) in_force: Vec<(String, Option<String>, String)>,
}

/// Classifies the asset known by `names` from `rules` (newest first, as
/// the store lists them). The newest rule wins — per column, and for the
/// asset as a whole — so a wrong classification is corrected by adding the
/// right one. The asset is never less restrictive than a column it holds.
pub(crate) fn classify(rules: &[ClassificationRule], names: &[String]) -> Classified {
    let mut asset_level: Option<&str> = None;
    let mut asset_rule: Option<(String, Option<String>, String)> = None;
    let mut columns: Vec<(String, String)> = Vec::new();
    let mut column_rules: Vec<(String, Option<String>, String)> = Vec::new();
    for rule in rules.iter().filter(|r| is_one_of(&r.asset, names)) {
        match rule.column.as_deref().filter(|c| !c.trim().is_empty()) {
            None => {
                if asset_level.is_none() {
                    asset_level = Some(rule.classification.as_str());
                    asset_rule = Some((rule.id.clone(), None, rule.classification.clone()));
                }
            }
            Some(column) => {
                if !columns.iter().any(|(c, _)| c == column) {
                    columns.push((column.to_owned(), rule.classification.clone()));
                    column_rules.push((
                        rule.id.clone(),
                        Some(column.to_owned()),
                        rule.classification.clone(),
                    ));
                }
            }
        }
    }
    let level = columns
        .iter()
        .map(|(_, level)| level.as_str())
        .chain(std::iter::once(asset_level.unwrap_or(DEFAULT_LEVEL)))
        .max_by_key(|level| rank(level))
        .unwrap_or(DEFAULT_LEVEL);
    Classified {
        level: level.to_owned(),
        from_rule: asset_level.is_some() || !columns.is_empty(),
        columns,
        in_force: asset_rule.into_iter().chain(column_rules).collect(),
    }
}

/// Every authored classification rule, newest first. A store failure is
/// logged and reads as "no rules": assets then show the default level.
pub(crate) async fn classification_rules(state: &AppState) -> Vec<ClassificationRule> {
    let Some(pg) = state.pg.as_deref() else {
        return Vec::new();
    };
    store::list_classification_rules(pg)
        .await
        .unwrap_or_else(|err| {
            tracing::warn!(?err, "catalog: classification rules unavailable");
            Vec::new()
        })
}

// ── Health ─────────────────────────────────────────────────────────────

/// A duration as a person says it: `8d 3h`, `5h 30m`, `45m`.
fn span(seconds: i64) -> String {
    let minutes = seconds / 60;
    let (days, hours) = (minutes / 1440, minutes / 60);
    if days >= 2 {
        format!("{days}d {}h", hours % 24)
    } else if hours >= 1 {
        format!("{hours}h {:02}m", minutes % 60)
    } else {
        format!("{minutes}m")
    }
}

/// An asset's health from what is actually measured about it, with one
/// line per signal saying why:
///
/// - freshness, when the asset has a target to be judged against;
/// - its quality checks that have a result.
///
/// `unhealthy` when a critical- or high-severity check failed; `degraded`
/// when it is late, or any other check failed or could not be judged;
/// `healthy` when every signal there is passes; `unknown`, with no
/// reasons, when there is no signal at all — never "healthy" by default.
pub(crate) fn health(
    lag_seconds: Option<i64>,
    target_seconds: Option<i64>,
    checks: &[Value],
) -> (&'static str, Vec<String>) {
    let mut reasons = Vec::new();
    let mut degraded = false;
    let mut unhealthy = false;

    if let (Some(lag), Some(target)) = (lag_seconds, target_seconds) {
        if lag <= target {
            reasons.push(format!(
                "Fresh: written {} ago, within its {} target",
                span(lag),
                span(target)
            ));
        } else {
            degraded = true;
            reasons.push(format!(
                "Late: written {} ago, expected within {}",
                span(lag),
                span(target)
            ));
        }
    }

    let text = |check: &Value, key: &str| {
        check
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let evaluated: Vec<&Value> = checks
        .iter()
        .filter(|c| c.get("status").and_then(Value::as_str).is_some())
        .collect();
    if !evaluated.is_empty() {
        let passed = evaluated
            .iter()
            .filter(|c| text(c, "status") == "passed")
            .count();
        reasons.push(format!(
            "{passed} of {} quality checks passed",
            evaluated.len()
        ));
        let failed: Vec<String> = evaluated
            .iter()
            .filter(|c| text(c, "status") == "failed")
            .map(|c| text(c, "name"))
            .collect();
        if !failed.is_empty() {
            reasons.push(format!("Failed: {}", failed.join(", ")));
        }
        if passed < evaluated.len() {
            degraded = true;
        }
        unhealthy = evaluated.iter().any(|c| {
            text(c, "status") == "failed"
                && matches!(text(c, "severity").as_str(), "critical" | "high")
        });
    }

    let status = if unhealthy {
        "unhealthy"
    } else if degraded {
        "degraded"
    } else if reasons.is_empty() {
        "unknown"
    } else {
        "healthy"
    };
    (status, reasons)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn policy(name: &str, status: &str, conditions: Option<&str>) -> Policy {
        Policy {
            id: format!("id-{name}"),
            name: name.to_owned(),
            status: status.to_owned(),
            kind: "Row filter".to_owned(),
            subjects: "Analyst".to_owned(),
            resources: "serving.mart_x".to_owned(),
            effect: "Permit with obligation".to_owned(),
            version: 1,
            owner: "governance".to_owned(),
            updated_at: "2026-09-30T00:00:00Z".to_owned(),
            conditions: conditions.map(str::to_owned),
        }
    }

    const MASK_EMAIL: &str = r#"{"roles":["Analyst"],"table":"serving.mart_x","mask":["email"],"rowFilter":"region = 'ID'"}"#;

    fn tables(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| (*n).to_owned()).collect()
    }

    /// Only a policy whose condition binds one of the asset's tables is
    /// listed; prose-only and other-table policies are not.
    #[test]
    fn lists_only_policies_bound_to_the_assets_tables() {
        let policies = [
            policy("mask-email", "ready", Some(MASK_EMAIL)),
            policy("legacy", "ready", Some("analysts may read aggregated data")),
            policy("no-condition", "ready", None),
            policy(
                "elsewhere",
                "ready",
                Some(r#"{"roles":["Analyst"],"table":"silver.other","mask":["x"]}"#),
            ),
        ];
        let summary = summarize_policies(&policies, &tables(&["SERVING.mart_x"]), &[], true);
        assert_eq!(summary.len(), 1);
        assert_eq!(summary[0]["name"], "mask-email");
        assert_eq!(summary[0]["table"], "serving.mart_x");
    }

    /// With `policy:read` the summary carries who the policy targets and
    /// its row filter; `appliesToYou` follows the caller's own roles.
    #[test]
    fn a_policy_reader_sees_roles_mask_and_row_filter() {
        let policies = [policy("mask-email", "ready", Some(MASK_EMAIL))];
        let roles = vec!["Governance Admin".to_owned()];
        let summary = summarize_policies(&policies, &tables(&["serving.mart_x"]), &roles, true);
        assert_eq!(summary[0]["appliesToYou"], false);
        assert_eq!(summary[0]["roles"], json!(["Analyst"]));
        assert_eq!(summary[0]["mask"], json!(["email"]));
        assert_eq!(summary[0]["rowFilter"], "region = 'ID'");
    }

    /// Without `policy:read`, a governed caller learns the policy applies
    /// and what it masks for them — never the other roles or the predicate.
    #[test]
    fn a_governed_caller_sees_their_mask_but_not_roles_or_the_filter() {
        let policies = [policy("mask-email", "ready", Some(MASK_EMAIL))];
        let analyst = vec!["Analyst".to_owned()];
        let summary = summarize_policies(&policies, &tables(&["serving.mart_x"]), &analyst, false);
        assert_eq!(summary[0]["appliesToYou"], true);
        assert_eq!(summary[0]["mask"], json!(["email"]));
        assert!(summary[0].get("roles").is_none());
        assert!(summary[0].get("rowFilter").is_none());

        // A caller it does not target, without `policy:read`, sees neither.
        let other = summarize_policies(&policies, &tables(&["serving.mart_x"]), &[], false);
        assert_eq!(other[0]["appliesToYou"], false);
        assert!(other[0].get("mask").is_none());
    }

    /// A draft is listed, so its author can find it, but enforces nothing.
    #[test]
    fn a_draft_policy_never_applies() {
        let policies = [policy("mask-email", "draft", Some(MASK_EMAIL))];
        let analyst = vec!["Analyst".to_owned()];
        let summary = summarize_policies(&policies, &tables(&["serving.mart_x"]), &analyst, false);
        assert_eq!(summary[0]["status"], "draft");
        assert_eq!(summary[0]["appliesToYou"], false);
    }

    /// An authored rule nothing has evaluated reports no verdict, rather
    /// than the table's placeholder one.
    #[test]
    fn an_unevaluated_rule_has_no_status() {
        let rule = QualityRule {
            blocks_publish: false,
            id: "r1".to_owned(),
            name: "orders_uniqueness".to_owned(),
            asset: "silver.orders".to_owned(),
            dimension: "uniqueness".to_owned(),
            threshold: "payment_id unique".to_owned(),
            severity: "high".to_owned(),
            last_status: None,
            last_run_at: None,
        };
        let check = rule_check(&rule, None);
        assert_eq!(check["status"], Value::Null);
        assert_eq!(check["lastRun"], Value::Null);
        assert_eq!(check["origin"], "rule");
        assert_eq!(check["evaluable"], true);

        // Once run, it reports that run — and nothing older.
        let run = LatestRun {
            status: "failed".to_owned(),
            value: "3 repeated values in 50 rows".to_owned(),
            at: "2026-10-01T09:00:00Z".to_owned(),
            asset: rule.asset.clone(),
            threshold: rule.threshold.clone(),
        };
        let ran = rule_check(&rule, Some(&run));
        assert_eq!(ran["status"], "failed");
        assert_eq!(ran["value"], "3 repeated values in 50 rows");
        assert_eq!(ran["lastRun"], "2026-10-01T09:00:00Z");
    }

    /// A threshold nobody can evaluate says so, with how to fix it.
    #[test]
    fn a_rule_in_prose_is_marked_not_evaluable() {
        let rule = QualityRule {
            blocks_publish: false,
            id: "r2".to_owned(),
            name: "email_verified_completeness".to_owned(),
            asset: "serving.mart_customer_segment".to_owned(),
            dimension: "completeness".to_owned(),
            threshold: ">= 95%".to_owned(),
            severity: "medium".to_owned(),
            last_status: None,
            last_run_at: None,
        };
        let check = rule_check(&rule, None);
        assert_eq!(check["evaluable"], false);
        assert!(
            check["hint"]
                .as_str()
                .is_some_and(|h| h.contains("not null"))
        );
    }

    /// A stated cadence gets half an interval of slack; a frequency this
    /// does not know gets no target, never a guessed one.
    #[test]
    fn a_known_frequency_allows_one_and_a_half_intervals() {
        assert_eq!(frequency_target_seconds("harian"), Some(129_600));
        assert_eq!(frequency_target_seconds(" Mingguan "), Some(907_200));
        assert_eq!(frequency_target_seconds(""), None);
        assert_eq!(frequency_target_seconds("sewaktu-waktu"), None);
    }

    /// A query reads a table when the table is in its FROM, on either
    /// engine's spelling — not when the name only appears in the text.
    #[test]
    fn reads_any_needs_the_table_in_the_query_not_just_in_its_text() {
        let orders = tables(&["bronze.orders"]);
        assert!(reads_any(
            "SELECT * FROM icecat_api.`bronze.orders` LIMIT 5",
            &orders
        ));
        // `WHERE 1` keeps this fixture clear of the R11 lint
        // (`ops/lint/check_bare_iceberg_count.py`), which reads test text
        // too and takes any unqualified row count over a `bronze.` name as
        // the defect it guards against. The query's meaning here is only
        // which table it reads.
        assert!(reads_any(
            "SELECT count(*) FROM iceberg.bronze.orders WHERE 1",
            &orders
        ));
        assert!(reads_any(
            "SELECT o.id FROM silver.x x JOIN bronze.orders o ON o.id = x.id",
            &orders
        ));
        // Another table whose name contains this one's.
        assert!(!reads_any("SELECT * FROM bronze.orders_archive", &orders));
        // The name in a literal, and the same table name in another zone.
        assert!(!reads_any(
            "SELECT 'bronze.orders' AS t FROM silver.x",
            &orders
        ));
        assert!(!reads_any("SELECT * FROM silver.orders", &orders));
        // Not SQL at all.
        assert!(!reads_any("orders, please", &orders));
    }

    fn id_list(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|i| (*i).to_owned()).collect()
    }

    #[test]
    fn use_keys_maps_the_three_id_shapes_to_the_keys_a_query_names() {
        let pairs = vec![
            ("orders".to_owned(), "commerce_orders".to_owned()),
            ("no-table".to_owned(), String::new()),
        ];
        let keys = use_keys(
            &id_list(&[
                "orders",
                "no-table",
                "silver.Clean",
                "serving.mart_x",
                "stray",
            ]),
            &pairs,
            false,
        );
        assert_eq!(
            keys.get("bronze.commerce_orders").map(String::as_str),
            Some("orders")
        );
        assert_eq!(
            keys.get("silver.clean").map(String::as_str),
            Some("silver.Clean")
        );
        assert_eq!(
            keys.get("serving.mart_x").map(String::as_str),
            Some("serving.mart_x")
        );
        // A Bronze row with no registry table, and an id of no known shape,
        // cannot be recognised in SQL and get no key.
        assert_eq!(keys.len(), 3);
    }

    #[test]
    fn a_dataset_also_owns_its_silver_table_only_where_bronze_cannot_be_read() {
        // DATA-11 review SHOULD-FIX 2.
        let pairs = vec![
            ("orders".to_owned(), "commerce_orders".to_owned()),
            ("users".to_owned(), "app_users".to_owned()),
        ];
        let ids = id_list(&["orders", "users", "silver.app_users"]);
        let with = use_keys(&ids, &pairs, true);
        assert_eq!(
            with.get("silver.commerce_orders").map(String::as_str),
            Some("orders")
        );
        // A listed Silver asset keeps its own key.
        assert_eq!(
            with.get("silver.app_users").map(String::as_str),
            Some("silver.app_users")
        );
        assert_eq!(
            with.get("bronze.app_users").map(String::as_str),
            Some("users")
        );
        let without = use_keys(&ids, &pairs, false);
        assert!(!without.contains_key("silver.commerce_orders"));
        assert_eq!(without.len(), 3);
        // A query on the Silver table counts for the dataset.
        let counts = use_counts(&id_list(&["SELECT * FROM silver.commerce_orders"]), &with);
        assert_eq!(counts.get("orders"), Some(&1));
    }

    #[test]
    fn use_counts_counts_a_query_once_per_asset_it_reads() {
        let keys = use_keys(
            &id_list(&["orders", "silver.clean", "serving.mart_x"]),
            &[("orders".to_owned(), "commerce_orders".to_owned())],
            false,
        );
        let sqls = id_list(&[
            "SELECT * FROM silver.clean",
            // Two tables: counts for both. Same table twice: counts once.
            "SELECT a.id FROM silver.clean a JOIN serving.mart_x b ON a.id = b.id",
            "SELECT * FROM silver.clean a JOIN silver.clean b ON a.id = b.id",
            "SELECT * FROM icecat_api.`bronze.commerce_orders`",
        ]);
        let counts = use_counts(&sqls, &keys);
        assert_eq!(counts.get("silver.clean"), Some(&3));
        assert_eq!(counts.get("serving.mart_x"), Some(&1));
        assert_eq!(counts.get("orders"), Some(&1));
    }

    #[test]
    fn use_counts_ignores_sql_that_does_not_parse_and_tables_nobody_lists() {
        let keys = use_keys(&id_list(&["silver.clean"]), &[], false);
        let sqls = id_list(&["silver.clean, please", "SELECT * FROM silver.other"]);
        assert!(use_counts(&sqls, &keys).is_empty());
    }

    fn mention(id: &str, sql: &str, owner: uuid::Uuid, status: &str, ms: i64) -> HistoryMention {
        HistoryMention {
            id: id.to_owned(),
            sql: sql.to_owned(),
            user_name: "someone".to_owned(),
            owner_id: Some(owner),
            at: "2026-10-01T08:00:00Z".to_owned(),
            status: status.to_owned(),
            duration_ms: ms,
            audit_event_id: Some(format!("audit-{id}")),
        }
    }

    fn columns(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| (*n).to_owned()).collect()
    }

    /// What `people_names` would answer for these `(id, name)` pairs.
    fn named(pairs: &[(uuid::Uuid, &str)]) -> HashMap<uuid::Uuid, String> {
        pairs
            .iter()
            .map(|(id, name)| (*id, (*name).to_owned()))
            .collect()
    }

    /// Counts cover everyone who really read the table; the query text
    /// shown back is only the caller's own.
    #[test]
    fn usage_counts_everyone_but_lists_only_the_callers_queries() {
        let (me, other) = (uuid::Uuid::from_u128(1), uuid::Uuid::from_u128(2));
        let mentions = [
            mention("q1", "SELECT * FROM silver.orders", me, "completed", 100),
            mention(
                "q2",
                "SELECT * FROM silver.orders WHERE id = 7",
                other,
                "completed",
                300,
            ),
            mention("q3", "SELECT * FROM silver.orders", other, "failed", 9_000),
            // Mentions the name without reading the table.
            mention(
                "q4",
                "SELECT * FROM silver.orders_archive",
                me,
                "completed",
                50,
            ),
        ];
        // `DATA-52`: the caller's own row is shown by the name of the person, never by
        // the id the history stores.
        let names = named(&[(me, "Rina Wijaya")]);
        let (usage, recent) = summarize_usage(
            &mentions,
            &tables(&["silver.orders"]),
            &[],
            me,
            false,
            &names,
        );
        // `DATA-15` F2: the keys were `queries7d` / `users7d`; the window is
        // 30 days now and the keys say no number of days.
        assert_eq!(usage["days"], 30);
        assert_eq!(usage["queries"], 3);
        assert_eq!(usage["users"], 2);
        // The failed run's nine seconds are not a latency.
        assert_eq!(usage["avgLatencyMs"], 200);
        assert_eq!(usage["basedOn"], 4);
        assert_eq!(usage["truncated"], false);
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0]["id"], "q1");
        assert_eq!(recent[0]["user"], "Rina Wijaya");
        assert_eq!(recent[0]["auditEventId"], "audit-q1");
    }

    /// A table nobody queried is a measured zero, not "not measured".
    #[test]
    fn usage_of_an_unqueried_table_is_zero() {
        let (usage, recent) = summarize_usage(
            &[],
            &tables(&["silver.orders"]),
            &[],
            uuid::Uuid::from_u128(1),
            false,
            &HashMap::new(),
        );
        assert_eq!(usage["queries"], 0);
        assert_eq!(usage["avgLatencyMs"], 0);
        assert_eq!(usage["frequentUsers"], json!([]));
        assert_eq!(usage["frequentQueries"], json!([]));
        assert_eq!(recent, [] as [serde_json::Value; 0]);
    }

    /// `DATA-15` F2: queries that differ only in their literals are one
    /// frequent query, and no literal reaches the answer.
    #[test]
    fn frequent_queries_group_by_literal_free_form_and_show_no_literal() {
        let (me, other) = (uuid::Uuid::from_u128(1), uuid::Uuid::from_u128(2));
        let mentions = [
            mention(
                "q1",
                "SELECT id FROM silver.orders WHERE name = 'Rina' AND n IN (1, 2)",
                other,
                "completed",
                10,
            ),
            mention(
                "q2",
                "SELECT id FROM silver.orders WHERE name = 'Budi' AND n IN (3, 4)",
                me,
                "completed",
                10,
            ),
            mention(
                "q3",
                "SELECT count() FROM silver.orders",
                me,
                "completed",
                10,
            ),
        ];
        let (usage, _) = summarize_usage(
            &mentions,
            &tables(&["silver.orders"]),
            &[],
            me,
            false,
            &HashMap::new(),
        );
        let frequent = usage["frequentQueries"].as_array().expect("a list");
        assert_eq!(frequent.len(), 2);
        assert_eq!(
            frequent[0]["sql"],
            "SELECT id FROM silver.orders WHERE name = ? AND n IN (?, ?)"
        );
        assert_eq!(frequent[0]["runs"], 2);
        assert_eq!(frequent[0]["lastAt"], "2026-10-01T08:00:00Z");
        let text = usage["frequentQueries"].to_string();
        assert!(!text.contains("Rina") && !text.contains("Budi"));
        assert_eq!(usage["unparsed"], 0);
    }

    // PR #106 review R1 BLOCKER 6
    #[test]
    fn frequent_queries_counts_only_completed_and_drops_unknown_quoted_identifiers() {
        let caller = uuid::Uuid::from_u128(1);
        let mentions = [
            // A failed query must NOT be counted in frequent queries
            mention(
                "q-failed",
                "SELECT id FROM silver.orders WHERE email = 'failed@corp.example'",
                caller,
                "failed",
                10,
            ),
            // A query with a quoted identifier that is not a known table or column must be dropped
            mention(
                "q-quoted-literal",
                r#"SELECT id FROM silver.orders WHERE email = "jane@corp.example""#,
                caller,
                "completed",
                10,
            ),
            // A valid completed query with known column
            mention(
                "q-ok",
                "SELECT id FROM silver.orders WHERE id = 100",
                caller,
                "completed",
                10,
            ),
        ];
        let (usage, _) = summarize_usage(
            &mentions,
            &tables(&["silver.orders"]),
            &["id".to_owned(), "email".to_owned()],
            caller,
            false,
            &HashMap::new(),
        );
        let frequent = usage["frequentQueries"].as_array().expect("a list");
        assert_eq!(frequent.len(), 1);
        assert_eq!(
            frequent[0]["sql"],
            "SELECT id FROM silver.orders WHERE id = ?"
        );
        let text = usage["frequentQueries"].to_string();
        assert!(!text.contains("jane@corp.example"));
        assert!(!text.contains("failed@corp.example"));
    }

    /// `DATA-15` F2, `DATA-52`: frequent users are counted per person, most active
    /// first, and shown by the name the user table holds for their id -- not by the
    /// text the history recorded with the query.
    #[test]
    fn frequent_users_are_named_from_the_user_table_and_ranked_by_their_queries() {
        let (a, b) = (uuid::Uuid::from_u128(1), uuid::Uuid::from_u128(2));
        let mut quiet = mention("q1", "SELECT * FROM silver.orders", a, "completed", 1);
        quiet.user_name = "quiet.old-handle".to_owned();
        let mut busy_1 = mention("q2", "SELECT * FROM silver.orders", b, "completed", 1);
        busy_1.user_name = "busy.old-handle".to_owned();
        let busy_2 = busy_1.clone();
        let names = named(&[(a, "Quiet"), (b, "Busy")]);
        let (usage, _) = summarize_usage(
            &[quiet, busy_1, busy_2],
            &tables(&["silver.orders"]),
            &[],
            a,
            false,
            &names,
        );
        assert_eq!(
            usage["frequentUsers"],
            json!([{"name": "Busy", "queries": 2}, {"name": "Quiet", "queries": 1}])
        );
    }

    /// `DATA-52` (QA `LH-DATA-12-01` F3, `TC-1730`): a person whose row is gone is
    /// "Unknown user", all such people share one row, and no id appears anywhere in
    /// the answer.
    #[test]
    fn a_person_who_no_longer_exists_is_unknown_user_and_never_an_id() {
        let (me, gone, also_gone) = (
            uuid::Uuid::from_u128(1),
            uuid::Uuid::from_u128(2),
            uuid::Uuid::from_u128(3),
        );
        let mut mine = mention("q1", "SELECT * FROM silver.orders", me, "completed", 1);
        mine.user_name = me.to_string();
        let mut theirs_1 = mention("q2", "SELECT * FROM silver.orders", gone, "completed", 1);
        theirs_1.user_name = gone.to_string();
        let mut theirs_2 = mention(
            "q3",
            "SELECT * FROM silver.orders",
            also_gone,
            "completed",
            1,
        );
        theirs_2.user_name = also_gone.to_string();
        let names = named(&[(me, "Rina Wijaya")]);
        let (usage, recent) = summarize_usage(
            &[mine, theirs_1, theirs_2],
            &tables(&["silver.orders"]),
            &[],
            me,
            false,
            &names,
        );
        assert_eq!(
            usage["frequentUsers"],
            json!([
                {"name": "Unknown user", "queries": 2},
                {"name": "Rina Wijaya", "queries": 1}
            ])
        );
        // Distinct ids, as before: the two deleted people are two people.
        assert_eq!(usage["users"], 3);
        let text = usage.to_string();
        for id in [me, gone, also_gone] {
            assert!(
                !text.contains(&id.to_string()),
                "the id {id} reached the answer"
            );
        }
        assert!(!json!(recent).to_string().contains(&me.to_string()));
    }

    /// `DATA-52`, review round 1 R3: a service identity's id has a name of its own, so
    /// its queries get its own row and never the "Unknown user" row of deleted people.
    #[test]
    fn a_service_identity_is_named_and_not_merged_with_deleted_people() {
        let (me, service, gone) = (
            uuid::Uuid::from_u128(1),
            uuid::Uuid::from_u128(2),
            uuid::Uuid::from_u128(3),
        );
        let mentions = [
            mention("q1", "SELECT * FROM silver.orders", me, "completed", 1),
            mention("q2", "SELECT * FROM silver.orders", service, "completed", 1),
            mention("q3", "SELECT * FROM silver.orders", service, "completed", 1),
            mention("q4", "SELECT * FROM silver.orders", gone, "completed", 1),
        ];
        // What `people_names` answers: the person, the service identity and not the
        // deleted id.
        let names = named(&[(me, "Rina Wijaya"), (service, "svc-reporting")]);
        let (usage, _) = summarize_usage(
            &mentions,
            &tables(&["silver.orders"]),
            &[],
            me,
            false,
            &names,
        );
        assert_eq!(
            usage["frequentUsers"],
            json!([
                {"name": "svc-reporting", "queries": 2},
                {"name": "Rina Wijaya", "queries": 1},
                {"name": "Unknown user", "queries": 1}
            ])
        );
    }

    /// `DATA-52`: a row with no owner id is named by the id its `user_name` holds (a row
    /// from before the ids) when that id has a name, and as stored when it is not an id.
    #[test]
    fn a_row_without_an_owner_is_named_by_the_id_in_its_user_name_or_shown_as_stored() {
        let person_id = uuid::Uuid::from_u128(7);
        let mut by_id = mention(
            "q1",
            "SELECT * FROM silver.orders",
            person_id,
            "completed",
            1,
        );
        by_id.owner_id = None;
        by_id.user_name = person_id.to_string();
        let mut anonymous = mention(
            "q2",
            "SELECT * FROM silver.orders",
            person_id,
            "completed",
            1,
        );
        anonymous.owner_id = None;
        anonymous.user_name = "anonymous".to_owned();
        let names = named(&[(person_id, "Rina Wijaya")]);
        let (usage, _) = summarize_usage(
            &[by_id, anonymous],
            &tables(&["silver.orders"]),
            &[],
            person_id,
            false,
            &names,
        );
        assert_eq!(
            usage["frequentUsers"],
            json!([
                {"name": "Rina Wijaya", "queries": 1},
                {"name": "anonymous", "queries": 1}
            ])
        );
    }

    /// `DATA-15` F2: a join adds the other table to `joinedTables`, once
    /// per statement, and adds nothing to the column counts.
    #[test]
    fn a_join_lists_the_other_table_and_counts_no_column() {
        let me = uuid::Uuid::from_u128(1);
        let mentions = [mention(
            "q1",
            "SELECT o.amount FROM silver.orders o JOIN silver.customers c ON c.id = o.cid \
             JOIN silver.customers d ON d.id = o.cid",
            me,
            "completed",
            10,
        )];
        let (usage, _) = summarize_usage(
            &mentions,
            &tables(&["silver.orders"]),
            &columns(&["amount", "cid"]),
            me,
            false,
            &HashMap::new(),
        );
        assert_eq!(
            usage["joinedTables"],
            json!([{"table": "silver.customers", "assetId": null, "queries": 1}])
        );
        assert_eq!(usage["columns"], json!([]));
        assert!(
            usage["columnsNote"]
                .as_str()
                .is_some_and(|n| n.contains("1 query that read several tables"))
        );
    }

    /// `DATA-15` F2: a statement that reads this table alone counts each
    /// of its columns once, however often the statement names it.
    #[test]
    fn a_single_table_statement_counts_each_column_once() {
        let me = uuid::Uuid::from_u128(1);
        let mentions = [
            mention(
                "q1",
                "SELECT amount, amount + 1 FROM silver.orders WHERE amount > 5 ORDER BY id",
                me,
                "completed",
                10,
            ),
            mention(
                "q2",
                "SELECT o.Amount FROM silver.orders o",
                me,
                "completed",
                10,
            ),
        ];
        let (usage, _) = summarize_usage(
            &mentions,
            &tables(&["silver.orders"]),
            &columns(&["amount", "id", "city"]),
            me,
            false,
            &HashMap::new(),
        );
        assert_eq!(
            usage["columns"],
            json!([{"name": "amount", "queries": 2}, {"name": "id", "queries": 1}])
        );
    }

    /// `DATA-15` F2: `truncated` is the caller's word that the history read
    /// came back full; `basedOn` is the rows read.
    #[test]
    fn a_full_history_read_is_reported_as_truncated() {
        let me = uuid::Uuid::from_u128(1);
        let mentions = [mention(
            "q1",
            "SELECT * FROM silver.orders",
            me,
            "completed",
            1,
        )];
        let (usage, _) = summarize_usage(
            &mentions,
            &tables(&["silver.orders"]),
            &[],
            me,
            true,
            &HashMap::new(),
        );
        assert_eq!(usage["truncated"], true);
        assert_eq!(usage["basedOn"], 1);
    }

    /// `DATA-15` F2: the asset page looks back 30 days, the search ranking
    /// keeps its 7.
    #[test]
    fn the_asset_page_and_the_ranking_have_their_own_windows() {
        assert_eq!(ASSET_USAGE_DAYS, 30);
        assert_eq!(USE_RANKING_DAYS, 7);
    }

    fn audit_event(action: &str, args: Value) -> lakehouse_store::audit::AuditEvent {
        lakehouse_store::audit::AuditEvent {
            id: "audit-1".to_owned(),
            at: "2026-10-01T08:00:00Z".to_owned(),
            principal_id: Some("u-1".to_owned()),
            principal_kind: Some("user".to_owned()),
            actor_label: Some("Rina".to_owned()),
            action: action.to_owned(),
            resource_kind: Some("catalog".to_owned()),
            resource_id: Some("silver.orders".to_owned()),
            args,
            outcome: "executed".to_owned(),
            detail: None,
            run_id: None,
            approval_id: None,
            session_id: None,
        }
    }

    /// `DATA-15` F3: the history names both people (the actor, and the
    /// grantee in the sentence), the permission and the day a grant ends.
    #[test]
    fn change_entries_name_a_grant_and_a_revoke_with_both_people() {
        let grant = change_entry(&audit_event(
            "catalog.grant",
            json!({
                "permission": "query:read",
                "grantee": "Bayu",
                "expiresAt": "2026-11-15T08:00:00.000Z",
            }),
        ));
        assert_eq!(grant["actor"], "Rina");
        assert_eq!(
            grant["summary"],
            "Granted query:read to Bayu until 2026-11-15"
        );

        let revoke = change_entry(&audit_event(
            "catalog.revoke",
            json!({ "permission": "query:read", "grantee": "Bayu" }),
        ));
        assert_eq!(revoke["actor"], "Rina");
        assert_eq!(revoke["summary"], "Revoked query:read from Bayu");
    }

    // PR #106 review R1 SHOULD-FIX DATA-12 3
    #[test]
    fn change_entries_format_governed_tags_in_plain_words() {
        let gov_edit = change_entry(&audit_event(
            "catalog.annotate",
            json!({ "fields": ["description", "governedTags"] }),
        ));
        assert_eq!(gov_edit["summary"], "Edited description, governed tags");
    }

    /// The history line says what was done in plain words, from the
    /// fields the audit event recorded.
    #[test]
    fn change_entries_say_what_was_edited_or_requested() {
        let edit = change_entry(&audit_event(
            "catalog.annotate",
            json!({ "fields": ["description", "owner"] }),
        ));
        assert_eq!(edit["actor"], "Rina");
        assert_eq!(edit["summary"], "Edited description, owner");
        assert_eq!(edit["at"], "2026-10-01T08:00:00Z");

        let request = change_entry(&audit_event(
            "catalog.access_request",
            json!({ "permission": "query:read" }),
        ));
        assert_eq!(request["summary"], "Requested query:read");

        // An older event recorded no permission.
        let bare = change_entry(&audit_event("catalog.access_request", json!({})));
        assert_eq!(bare["summary"], "Requested access");

        // What was added for the asset's table, in the same list.
        for (action, args, summary) in [
            (
                "catalog.classify",
                json!({ "column": "email", "classification": "restricted" }),
                "Classified column email as restricted",
            ),
            (
                "catalog.classify",
                json!({ "column": null, "classification": "public" }),
                "Classified the asset as public",
            ),
            (
                "catalog.sla_set",
                json!({ "minutes": 2160 }),
                "Set the freshness target to 36h 00m",
            ),
            (
                "quality.rule_create",
                json!({ "name": "orders_id_unique" }),
                "Added quality rule orders_id_unique",
            ),
            (
                "quality.rule_update",
                json!({
                    "name": "orders_id_unique",
                    "changed": ["threshold", "severity"],
                    "threshold": "order_id unique",
                    "asset": "silver.orders",
                    "severity": "high",
                }),
                "Changed quality rule orders_id_unique: threshold to \"order_id unique\", severity to high",
            ),
            (
                "quality.rule_update",
                json!({
                    "name": "orders_id_unique",
                    "changed": ["asset"],
                    "threshold": "order_id unique",
                    "asset": "silver.orders_clean",
                    "severity": "high",
                }),
                "Changed quality rule orders_id_unique: table to silver.orders_clean",
            ),
            (
                "quality.rule_update",
                json!({ "name": "orders_id_unique", "threshold": "order_id unique" }),
                "Changed quality rule orders_id_unique",
            ),
            (
                "quality.rule_delete",
                json!({ "name": "orders_id_unique" }),
                "Deleted quality rule orders_id_unique",
            ),
            (
                "policy.create",
                json!({ "name": "mask-email" }),
                "Added policy mask-email",
            ),
            (
                "policy.enforce",
                json!({ "name": "mask-email" }),
                "Enforced policy mask-email",
            ),
            (
                "policy.suspend",
                json!({ "name": "mask-email" }),
                "Stopped enforcing policy mask-email",
            ),
            (
                "policy.delete",
                json!({ "name": "mask-email", "enforced": true }),
                "Deleted policy mask-email (it was enforced)",
            ),
            (
                "policy.delete",
                json!({ "name": "mask-email", "enforced": false }),
                "Deleted policy mask-email",
            ),
        ] {
            assert_eq!(
                change_entry(&audit_event(action, args))["summary"],
                summary,
                "{action}"
            );
        }
    }

    /// What was taken back reads as plainly as what was added.
    #[test]
    fn change_entries_say_what_was_taken_back() {
        for (action, args, summary) in [
            (
                "catalog.declassify",
                json!({ "column": "email", "classification": "restricted" }),
                "Removed the classification of column email (restricted)",
            ),
            (
                "catalog.declassify",
                json!({ "column": null, "classification": "public" }),
                "Removed the classification of the asset (public)",
            ),
            (
                "catalog.sla_remove",
                json!({ "minutes": 2160 }),
                "Removed the freshness target",
            ),
        ] {
            let entry = change_entry(&audit_event(action, args));
            assert_eq!(entry["summary"], summary, "{action}");
        }
    }

    /// `DATA-12` F6: each mark action has its sentence, and the note's text
    /// is never part of it.
    #[test]
    fn change_entries_say_what_mark_was_set_or_removed() {
        for (action, args, summary) in [
            ("catalog.certify", json!({}), "Marked certified"),
            (
                "catalog.deprecate",
                json!({ "note": "Superseded by the monthly mart", "replacementAssetId": null }),
                "Marked deprecated",
            ),
            (
                "catalog.deprecate",
                json!({ "note": "Superseded by the monthly mart", "replacementAssetId": "silver.orders_v2" }),
                "Marked deprecated: use silver.orders_v2",
            ),
            (
                "catalog.uncertify",
                json!({ "was": "certified" }),
                "Removed the certified mark",
            ),
            (
                "catalog.uncertify",
                json!({ "was": "deprecated" }),
                "Removed the deprecated mark",
            ),
            (
                "catalog.uncertify",
                json!({}),
                "Removed the certified / deprecated mark",
            ),
        ] {
            let entry = change_entry(&audit_event(action, args));
            assert_eq!(entry["summary"], summary, "{action}");
            assert!(
                !entry["summary"].as_str().unwrap().contains("Superseded"),
                "the note's text must not be in the history line"
            );
        }
    }

    fn rule(asset: &str, column: Option<&str>, level: &str) -> ClassificationRule {
        ClassificationRule {
            id: format!("c-{asset}-{column:?}-{level}"),
            asset: asset.to_owned(),
            column: column.map(str::to_owned),
            classification: level.to_owned(),
            confidence: 1,
            review_status: "reviewed".to_owned(),
            masking_rule: None,
        }
    }

    /// No rule: the default level, and it says it is the default.
    #[test]
    fn an_unclassified_asset_is_internal_by_default() {
        let other = [rule("silver.other", None, "restricted")];
        let c = classify(&other, &tables(&["silver.orders"]));
        assert_eq!(c.level, "internal");
        assert!(!c.from_rule);
        assert_eq!(
            c.columns,
            [] as [(std::string::String, std::string::String); 0]
        );
    }

    /// The newest rule wins, so a mistake is fixed by adding the right
    /// rule; and the asset is at least as restrictive as its columns.
    #[test]
    fn the_newest_rule_wins_and_a_column_raises_the_asset() {
        // Newest first, as the store lists them.
        let rules = [
            rule("silver.orders", None, "public"),
            rule("silver.orders", Some("email"), "confidential"),
            rule("SILVER.ORDERS", None, "restricted"),
            rule("silver.orders", Some("email"), "restricted"),
            rule("silver.orders", Some("card"), "restricted"),
        ];
        let c = classify(&rules, &tables(&["silver.orders"]));
        assert!(c.from_rule);
        assert_eq!(
            c.columns,
            vec![
                ("email".to_owned(), "confidential".to_owned()),
                ("card".to_owned(), "restricted".to_owned()),
            ]
        );
        // The asset rule says public; the card column makes it restricted.
        assert_eq!(c.level, "restricted");
        // The rules that won, the asset's own first: what a reader removes
        // to take a classification back. The older rules are not among them.
        assert_eq!(
            c.in_force,
            vec![
                (rules[0].id.clone(), None, "public".to_owned()),
                (
                    rules[1].id.clone(),
                    Some("email".to_owned()),
                    "confidential".to_owned()
                ),
                (
                    rules[4].id.clone(),
                    Some("card".to_owned()),
                    "restricted".to_owned()
                ),
            ]
        );

        let asset_only = classify(&rules[..1], &tables(&["silver.orders"]));
        assert_eq!(asset_only.level, "public");
    }

    fn check(name: &str, status: Option<&str>, severity: &str) -> Value {
        json!({ "name": name, "status": status, "severity": severity })
    }

    const DAY: i64 = 86_400;

    /// Nothing measured is "unknown" — never healthy by default.
    #[test]
    fn health_is_unknown_without_any_signal() {
        assert_eq!(health(None, None, &[]), ("unknown", Vec::new()));
        // An age with no target, and a rule nobody ran, are not signals.
        let unrun = [check("orders_unique", None, "high")];
        assert_eq!(health(Some(9 * DAY), None, &unrun).0, "unknown");
    }

    #[test]
    fn health_follows_freshness_and_quality() {
        let (status, reasons) = health(Some(5 * 3600 + 1800), Some(36 * 3600), &[]);
        assert_eq!(status, "healthy");
        assert_eq!(
            reasons,
            vec!["Fresh: written 5h 30m ago, within its 36h 00m target"]
        );

        let (status, reasons) = health(Some(8 * DAY + 3 * 3600), Some(36 * 3600), &[]);
        assert_eq!(status, "degraded");
        assert_eq!(
            reasons,
            vec!["Late: written 8d 3h ago, expected within 36h 00m"]
        );

        let checks = [
            check("rows", Some("passed"), "low"),
            check("region_filled", Some("failed"), "medium"),
        ];
        let (status, reasons) = health(None, None, &checks);
        assert_eq!(status, "degraded");
        assert_eq!(
            reasons,
            vec!["1 of 2 quality checks passed", "Failed: region_filled"]
        );
    }

    /// A failed check that matters makes the asset unhealthy, even when
    /// it is fresh.
    #[test]
    fn a_failed_high_severity_check_is_unhealthy() {
        let checks = [check("id_unique", Some("failed"), "high")];
        assert_eq!(health(Some(60), Some(DAY), &checks).0, "unhealthy");
        // "warning" — nothing to check — degrades, it does not fail.
        let warned = [check("id_unique", Some("warning"), "high")];
        assert_eq!(health(None, None, &warned).0, "degraded");
    }

    #[test]
    fn an_observed_verdict_keeps_its_result() {
        let observed = json!({
            "id": "q-7", "name": "row_count", "asset": "orders", "dimension": "completeness",
            "threshold": "row_count > 0 & does not drop >50%", "severity": "high",
            "lastStatus": "failed", "lastRunAt": "2026-09-30 01:00:00",
        });
        let check = observed_check(&observed);
        assert_eq!(check["id"], "orders/row_count");
        assert_eq!(check["status"], "failed");
        assert_eq!(check["lastRun"], "2026-09-30 01:00:00");
        assert_eq!(check["origin"], "observed");
    }

    /// `people_names` over a real Postgres (review round 1 R1 and R4): the read
    /// `usage` makes, not a hand-made map.
    mod names {
        // Force-links `lakehouse-test-support` so its `#[ctor]` Postgres
        // testcontainer bootstrap runs for this test binary.
        use lakehouse_auth::PrincipalId;
        use lakehouse_test_support as _;
        use uuid::Uuid;

        use super::*;

        fn principal(id: Uuid, tenants: &[Uuid], name: &str) -> Principal {
            Principal {
                id: PrincipalId::User(id),
                tenant_ids: tenants.to_vec(),
                display_name: name.to_owned(),
                permissions: lakehouse_auth::PermissionSet::parse(""),
                provider: "session".to_owned(),
                must_change_password: false,
                role_names: Vec::new(),
            }
        }

        async fn person(pool: &PgPool, name: &str) -> Uuid {
            let clean = name.replace(' ', ".").to_lowercase();
            sqlx::query_scalar(
                "INSERT INTO app_user (name, username, email) VALUES ($1, $2, $3) RETURNING id",
            )
            .bind(name)
            .bind(format!("{clean}@example.test"))
            .bind(format!("{clean}@example.test"))
            .fetch_one(pool)
            .await
            .unwrap()
        }

        async fn tenant(pool: &PgPool, slug: &str) -> Uuid {
            sqlx::query_scalar(
                "INSERT INTO tenant (name, slug, plan, residency) \
                 VALUES ($1, $1, 'team', 'eu') RETURNING id",
            )
            .bind(slug)
            .fetch_one(pool)
            .await
            .unwrap()
        }

        async fn in_tenant(pool: &PgPool, user: Uuid, tenant: Uuid) {
            sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2)")
                .bind(user)
                .bind(tenant)
                .execute(pool)
                .await
                .unwrap();
        }

        fn mentioned(id: &str, owner: Uuid) -> HistoryMention {
            HistoryMention {
                id: id.to_owned(),
                sql: "SELECT * FROM silver.orders".to_owned(),
                user_name: owner.to_string(),
                owner_id: Some(owner),
                at: "2026-10-01T08:00:00Z".to_owned(),
                status: "completed".to_owned(),
                duration_ms: 10,
                audit_event_id: None,
            }
        }

        /// Review round 1 R1: the name of a person of another tenant is never
        /// answered, so their row is "Unknown user" and their name is nowhere in
        /// the usage; the person who shares the caller's tenant is named.
        #[sqlx::test(migrations = "../../migrations")]
        async fn a_name_of_another_tenants_person_never_reaches_the_usage(pool: PgPool) {
            let here = tenant(&pool, "acme").await;
            let elsewhere = tenant(&pool, "globex").await;
            let me = person(&pool, "rina").await;
            let ours = person(&pool, "ann ours").await;
            let theirs = person(&pool, "bob theirs").await;
            in_tenant(&pool, me, here).await;
            in_tenant(&pool, ours, here).await;
            in_tenant(&pool, theirs, elsewhere).await;

            let mentions = [
                mentioned("q1", ours),
                mentioned("q2", theirs),
                mentioned("q3", theirs),
            ];
            let caller = principal(me, &[here], "rina");
            let names = people_names(&pool, &mentions, &caller).await;
            assert_eq!(names.get(&ours).map(String::as_str), Some("ann ours"));
            assert!(!names.contains_key(&theirs));

            let (usage, _) = summarize_usage(
                &mentions,
                &tables(&["silver.orders"]),
                &[],
                me,
                false,
                &names,
            );
            assert_eq!(
                usage["frequentUsers"],
                json!([
                    {"name": "Unknown user", "queries": 2},
                    {"name": "ann ours", "queries": 1}
                ])
            );
            assert!(!usage.to_string().contains("bob theirs"));
        }

        /// Review round 1 R3: a service identity's id is in no `app_user` row, and the
        /// second read names it, so an existing caller is not reported as a person who
        /// no longer exists nor merged into their row.
        #[sqlx::test(migrations = "../../migrations")]
        async fn a_service_identity_is_shown_by_its_own_name(pool: PgPool) {
            let here = tenant(&pool, "acme").await;
            let me = person(&pool, "rina").await;
            in_tenant(&pool, me, here).await;
            let service: Uuid = sqlx::query_scalar(
                "INSERT INTO service_identity (name, environment, expires_at) \
                 VALUES ('svc-reporting', 'test', now() + interval '1 day') RETURNING id",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            // A person whose row is gone: only an id is left in the history.
            let gone = Uuid::new_v4();

            let mentions = [mentioned("q1", service), mentioned("q2", gone)];
            let caller = principal(me, &[here], "rina");
            let names = people_names(&pool, &mentions, &caller).await;
            assert_eq!(
                names.get(&service).map(String::as_str),
                Some("svc-reporting")
            );
            assert!(!names.contains_key(&gone));

            let (usage, _) = summarize_usage(
                &mentions,
                &tables(&["silver.orders"]),
                &[],
                me,
                false,
                &names,
            );
            assert_eq!(
                usage["frequentUsers"],
                json!([
                    {"name": "Unknown user", "queries": 1},
                    {"name": "svc-reporting", "queries": 1}
                ])
            );
        }

        fn state_for(pool: &PgPool) -> AppState {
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
            AppState::new(crate::config::Config::from_map(&env).expect("a valid test Config"))
        }

        async fn ran(pool: &PgPool, id: &str, owner: Uuid) {
            sqlx::query(
                "INSERT INTO query_history \
                   (id, sql, user_name, status, duration_ms, scanned_bytes, cost_units, \
                    workload_class, engine, owner_id) \
                 VALUES ($1, 'SELECT * FROM silver.orders', $2, 'completed', 10, 0, 0, \
                         'hot-analytics', 'trino', $3)",
            )
            .bind(id)
            .bind(owner.to_string())
            .bind(owner)
            .execute(pool)
            .await
            .unwrap();
        }

        /// Review round 1 R4: the whole path — `usage` asks `people_names`, which asks the
        /// store. A named person and the caller are named, a blank name and an id with no
        /// row are "Unknown user", and a lookup that cannot run names only the caller.
        #[sqlx::test(migrations = "../../migrations")]
        async fn the_asset_usage_names_people_through_the_read_not_a_hand_made_map(pool: PgPool) {
            let here = tenant(&pool, "acme").await;
            let me = person(&pool, "Rina Wijaya").await;
            let named = person(&pool, "Ann Ours").await;
            let blank = person(&pool, "").await;
            in_tenant(&pool, me, here).await;
            in_tenant(&pool, named, here).await;
            in_tenant(&pool, blank, here).await;
            // An id with no `app_user` row: a person who was deleted.
            let gone = Uuid::new_v4();
            for (id, owner) in [("q1", me), ("q2", named), ("q3", blank), ("q4", gone)] {
                ran(&pool, id, owner).await;
            }

            let caller = principal(me, &[here], "Rina Wijaya");
            let state = state_for(&pool);
            let (usage, _) = usage(&state, &caller, &tables(&["silver.orders"]), &[]).await;

            assert_eq!(
                usage["frequentUsers"],
                json!([
                    {"name": "Unknown user", "queries": 2},
                    {"name": "Ann Ours", "queries": 1},
                    {"name": "Rina Wijaya", "queries": 1}
                ])
            );
            assert!(!usage.to_string().contains(&blank.to_string()));

            // The lookup cannot run (the pool is closed): the caller is still named, and
            // nobody else is, rather than the whole usage becoming "not measured".
            pool.close().await;
            let names = people_names(&pool, &[mentioned("q1", named)], &caller).await;
            assert_eq!(names, HashMap::from([(me, "Rina Wijaya".to_owned())]));
        }
    }
}
