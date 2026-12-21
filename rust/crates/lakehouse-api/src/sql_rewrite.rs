//! Enforcement-side SQL rewriter: applies masking and row-filter
//! obligations to a query before it ever reaches `ClickHouse`.
//!
//! # Why table substitution, not expression rewriting (WS7 plan, Hard
//! Requirement 1)
//!
//! An earlier draft masked individual `Expr` leaves inside the `SELECT`
//! projection list. That is unsound: a masked column left clear in
//! `WHERE`/`GROUP BY`/`ORDER BY`/`HAVING`/`JOIN ... ON`/a window
//! `PARTITION BY` is a value oracle (`SELECT count() FROM t WHERE email
//! LIKE 'a%'`, then bisect), and projection-list rewriting cannot see
//! through `ClickHouse`'s dynamic selectors (`COLUMNS('e.*')`, `*
//! EXCEPT (...)`, `* REPLACE (...)`, a qualified `t.*`) or a lambda body
//! at all, since none of those name a column as a leaf
//! `Expr::Identifier`/`Expr::CompoundIdentifier`.
//!
//! The fix is table substitution: wherever a governed table is read —
//! any `FROM`/`JOIN`, at any nesting depth, inside a CTE's own
//! definition, inside each `UNION` branch — the `TableFactor::Table`
//! node naming it is replaced with a derived table that projects every
//! real column (masked ones rewritten) and applies the row filter in
//! its own `WHERE`. Everything outside that derived table then reads
//! only the already-masked, already-filtered projection; no other
//! construct needs to be individually recognized or walked.
//!
//! Unparseable input, a construct outside the supported set, or a
//! governed table this module cannot prove it fully understands is
//! **refused** (an `Err`), never silently passed through unmodified.

/// Real, observed `(label, sql)` results — hand-transcribed, never
/// guessed — from
/// `parses_real_repository_query_shapes::record_m1_class_parse_results`
/// (WS7 item B1 Step 3), run with `cargo test -p lakehouse-api --lib
/// sql_rewrite:: -- --nocapture` against `sqlparser` 0.62.0 with
/// `ClickHouseDialect`. Of the twelve M1-listed leak classes, eleven
/// parse under `ClickHouseDialect` today (`ARRAY JOIN` included) and are
/// proven safe by `table_substitution`'s own tests (WS7 item B3) instead.
/// Only `with_scalar_alias` (`WITH 2024 AS target_year SELECT * FROM
/// silver.customers WHERE tahun = target_year` — a bare numeric-literal
/// `WITH` binding, distinct from a `WITH ... AS (<query>)` CTE) is
/// rejected by `sqlparser` 0.62.0's `ClickHouseDialect` grammar; it is
/// refused end-to-end (`RewriteError::Unparseable`), never silently
/// treated as touching no governed table — see
/// `refuses_unparseable_shapes::every_recorded_unparseable_class_is_refused_end_to_end`
/// (WS7 item B4).
#[allow(
    dead_code,
    reason = "only a #[cfg(test)] reader exists (WS7 item B4's \
              refuses_unparseable_shapes module); never reachable from the \
              lakehouse-api binary target until Phase C wires enforce() in"
)]
pub(crate) const REFUSED_UNPARSEABLE: &[(&str, &str)] = &[(
    "with_scalar_alias",
    "WITH 2024 AS target_year SELECT * FROM silver.customers WHERE tahun = target_year",
)];

use std::collections::HashSet;
use std::convert::Infallible;
use std::ops::ControlFlow;

use sqlparser::ast::{Query, TableFactor, Visit, Visitor};
use sqlparser::dialect::Dialect;
use sqlparser::parser::Parser;

/// Collects every [`Query`] node anywhere in a visited AST — the
/// top-level query itself, each CTE's own body, every subquery no
/// matter how deeply nested (a `FROM`, a `WHERE`/`HAVING` predicate, a
/// `SELECT`-list expression, a function argument, a `UNION` branch, a
/// derived table) — via `sqlparser`'s own derived `Visit` traversal
/// (the `visitor` Cargo feature enabled in this crate's `Cargo.toml`),
/// never a hand-written recursive match over every `Expr` variant that
/// could silently miss one. [`referenced_tables`] and
/// [`substitute_governed_tables`] (WS7 item B3) both start from this same
/// flattening, so neither can miss a table hiding inside an expression
/// position the other author did not think to hand-enumerate.
struct QueryCollector {
    found: Vec<Query>,
}

impl Visitor for QueryCollector {
    type Break = Infallible;

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<Infallible> {
        self.found.push(query.clone());
        ControlFlow::Continue(())
    }
}

/// Every [`Query`] node reachable from `stmt`, flattened — see
/// [`QueryCollector`].
fn all_queries(stmt: &sqlparser::ast::Statement) -> Vec<Query> {
    let mut collector = QueryCollector { found: Vec::new() };
    let _: ControlFlow<Infallible> = stmt.visit(&mut collector);
    collector.found
}

/// Every real table (never a CTE alias) referenced anywhere in `sql`,
/// canonicalized to `"schema.table"` — see [`canonicalize`]. `None`
/// means `sql` did not parse under `dialect` at all; the caller treats
/// that as "cannot prove this query touches no governed table" and
/// refuses per the fail-closed rule (WS7 plan, Hard Requirement 2).
/// Read-only: used to decide WHICH tables need substitution before
/// [`substitute_governed_tables`]'s mutating pass runs (WS7 item B3), and
/// (unlike that pass) collapses a self-join's two occurrences of the
/// same table into one name — a call site that needs every AST
/// POSITION, not just every distinct name, uses WS7 item B3's
/// `substitute_governed_tables` directly.
///
/// A bare, unqualified table name is excluded here whenever it matches
/// a CTE alias declared ANYWHERE in `sql` (not lexically scoped to the
/// exact position), compared AS WRITTEN — exact case, never case-folded.
/// `ClickHouse` matches a `WITH` name by exact case (BLD-1 part 1 D6a /
/// review R2-B1), so `WITH T AS (SELECT 1) SELECT * FROM t` reads a REAL
/// table `t` in the connection's database, not the CTE. Folding both
/// sides (the old behaviour, SEC-73) silently dropped that `t` from this
/// result — and therefore from the tenant gate, which reads this same
/// collector through [`gate_targets`]. Governing policy keys are authored
/// fully qualified (`policy_engine::PolicyCondition::table`, e.g.
/// `"serving.mart_x"`), so a bare 1-part name is never a governed key
/// itself; it must nonetheless reach the gate, which is why the
/// comparison here is exact.
pub fn referenced_tables(sql: &str, dialect: &dyn Dialect) -> Option<Vec<String>> {
    let statements = Parser::parse_sql(dialect, sql).ok()?;
    Some(
        referenced_tables_of(&statements)
            .into_iter()
            .map(|key| key.short)
            .collect(),
    )
}

/// Every real table in `sql` with both its short and its full key — the
/// three-part-aware counterpart of [`referenced_tables`]. `None` when the
/// statement does not parse, which the fail-closed rewrite treats as
/// "cannot prove no governed table is touched".
#[must_use]
pub fn referenced_table_keys(sql: &str, dialect: &dyn Dialect) -> Option<Vec<TableKeys>> {
    let statements = Parser::parse_sql(dialect, sql).ok()?;
    Some(referenced_tables_of(&statements).into_iter().collect())
}

/// Both keys of one table reference, used to bind policies authored with
/// three parts (`erp_pg.public.customers`) to that catalog and no other,
/// while a two-part policy (`public.customers`) still binds to every
/// catalog's table of that name (`BI-44` slice 2).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TableKeys {
    /// The historical `"schema.table"` key. A three-part name drops its
    /// leading catalog, exactly as [`canonicalize`] always did.
    pub short: String,
    /// The full lowercased dotted name, including the catalog when the
    /// query wrote one. Equals `short` for one- and two-part names.
    pub full: String,
}

impl TableKeys {
    /// Derives both keys from the already-lowercased parts of an identifier.
    fn from_parts(parts: &[String]) -> Self {
        Self {
            short: canonicalize(parts),
            full: canonicalize_full(parts),
        }
    }
}

/// Every real table the queries in `statements` reference, with BOTH keys,
/// so a caller that needs catalog-scoped policy lookup sees the full name
/// as well as the historical short one. The one collector behind
/// [`referenced_tables`], [`referenced_table_keys`] and the tenant gate
/// (`AGENTS.md` rule 4).
fn referenced_tables_of(statements: &[Statement]) -> HashSet<TableKeys> {
    let mut queries = Vec::new();
    for stmt in statements {
        queries.extend(all_queries(stmt));
    }
    // SEC-73: keep the names AS WRITTEN. ClickHouse matches a `WITH` name
    // by exact case, so a bare reference that differs only in case is a
    // real table in the connection's database, not the CTE — it must not
    // be dropped from the gate's targets or the rewrite's substitution
    // set. `object_name_parts` lowercases for canonical table keys and is
    // deliberately not used here.
    let ctes: HashSet<String> = queries
        .iter()
        .flat_map(|q| q.with.iter())
        .flat_map(|with| with.cte_tables.iter())
        .map(|cte| cte.alias.name.value.clone())
        .collect();
    let mut out = HashSet::new();
    for query in &queries {
        for twj in top_level_table_with_joins(query) {
            collect_table_factor_keys(&twj.relation, &ctes, &mut out);
            for join in &twj.joins {
                collect_table_factor_keys(&join.relation, &ctes, &mut out);
            }
        }
    }
    out
}

/// What the tenant gate must check for a statement.
///
/// Either the tables the statement names — the gate checks each of them,
/// whatever the statement's kind — or the fact that it lists objects
/// without naming one table, which no table-level check can cover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateTargets {
    /// The tables the statement names, canonicalised (see [`canonicalize`])
    /// and sorted, so the same statement always hands the gate the same
    /// list.
    ///
    /// An Iceberg metadata table is named as its base table: a statement
    /// reading `bronze.orders$files` (or `"bronze"."orders$partitions"`)
    /// hands the gate `bronze.orders`, the table whose access decides it
    /// (`SEC-98`, QA `LH-ADM-18-01`). Reading a table's metadata is reading
    /// that table.
    Tables(Vec<String>),
    /// The statement lists objects (`SHOW TABLES`, `SHOW DATABASES`, ...)
    /// without naming one table to gate.
    ListsObjects,
    /// The statement reads a catalog's own metadata (`information_schema`,
    /// Trino's `system`/`jmx` catalogs, or a catalog's `system` schema).
    ///
    /// Such a read lists every tenant's schemas, tables and columns, so a
    /// narrowed caller is refused it; the catalog's own tenant is one of
    /// those callers in a deployment that holds several (`SEC-98`, QA
    /// `LH-ADM-18-01`). The caller decides, because only the caller knows
    /// the caller's reach.
    CatalogMetadata {
        /// The metadata object as the statement named it — the fixed
        /// refusal sentence names it and nothing upstream does.
        table: String,
    },
    /// A table reference with a `$` metadata suffix this guard does not
    /// know. Refused for every caller (`SEC-98`): the guard cannot prove
    /// what such a name reads, so it does not pass it along.
    UnknownMetadata {
        /// The reference as the statement named it, for the refusal
        /// sentence.
        table: String,
    },
}

/// The tables `sql` names, or that it lists objects without naming one
/// table — what the tenant gate must check, from ONE parse.
///
/// A statement that names tables is gated table by table: a `SELECT`'s
/// tables are the ones [`referenced_tables`] finds in it (the SAME
/// collector, not a second one), a `DESCRIBE`/`DESC` gates the table it
/// names, and a `SHOW COLUMNS FROM tbl` gates `tbl`. A statement that
/// lists objects without naming one table names no table the gate could
/// check, so it is reported as [`GateTargets::ListsObjects`] and the
/// caller decides who may run it — never as "no tables", which would let
/// it through unchecked.
///
/// Several statements in one input are gated as ONE: any statement that
/// lists objects makes the whole input a listing (fail closed), otherwise
/// the tables of every statement are unioned, so a table named by any
/// statement is gated.
///
/// `None` means `sql` did not parse at all. The caller refuses such a
/// statement anyway — the policy rewrite refuses it first — so the gate
/// adds nothing to it.
///
/// # Which `Statement` variant each form becomes (sqlparser 0.63)
///
/// `ClickHouseDialect` and `GenericDialect` agree on every form below:
/// - `DESCRIBE x` / `DESC x` become `Statement::ExplainTable { table_name, .. }`
///   (`ast/mod.rs:4661-4674`). `ClickHouseDialect::describe_requires_table_keyword()`
///   is `true` (`dialect/clickhouse.rs:50-52`), and both spellings parse
///   anyway — the `TABLE` keyword is optional in the grammar.
/// - `SHOW COLUMNS FROM tbl` / `FROM db.tbl` become
///   `Statement::ShowColumns { show_options, .. }`, the named table at
///   `show_options.show_in.parent_name` (`ast/mod.rs:4186-4193`,
///   `:11064-11072`; the parser fills it in `parser/mod.rs:21051-21064`).
/// - `SHOW TABLES [FROM db]` becomes `Statement::ShowTables { show_options, .. }`
///   (`ast/mod.rs:4252-4265`): the database lands in the same
///   `parent_name`, and it is a DATABASE, not a table to gate.
/// - `SHOW DATABASES` / `SHOW SCHEMAS` become `Statement::ShowDatabases` /
///   `Statement::ShowSchemas` (`ast/mod.rs:4208-4235`).
/// - `EXPLAIN DESCRIBE x` does NOT parse at all (`parser/mod.rs:14480-14483`:
///   "Explain must be root of the plan"), so it is a `None`.
#[must_use]
pub fn gate_targets(sql: &str, dialect: &dyn Dialect) -> Option<GateTargets> {
    let statements = Parser::parse_sql(dialect, sql).ok()?;
    let mut tables: HashSet<String> = HashSet::new();
    for stmt in &statements {
        match statement_gate_targets(stmt) {
            GateTargets::Tables(named) => tables.extend(named),
            // Fail closed: one statement that lists objects, names an
            // unknown metadata table or reads a catalog's own metadata
            // decides the whole input, whatever the others name.
            refusal @ (GateTargets::ListsObjects
            | GateTargets::CatalogMetadata { .. }
            | GateTargets::UnknownMetadata { .. }) => return Some(refusal),
        }
    }
    // Sorted: the same statement must hand the gate the same list every
    // time.
    let mut tables: Vec<String> = tables.into_iter().collect();
    tables.sort();
    Some(GateTargets::Tables(tables))
}

/// What ONE statement means to the tenant gate — see [`gate_targets`].
fn statement_gate_targets(stmt: &Statement) -> GateTargets {
    match stmt {
        // A query's tables are the ones `referenced_tables` finds in it.
        Statement::Query(_) => {
            classify_table_keys(referenced_tables_of(std::slice::from_ref(stmt)))
        }
        Statement::Explain { statement, .. } => statement_gate_targets(statement),
        Statement::ExplainTable { table_name, .. } => {
            classify_table_keys([table_keys_of(table_name)])
        }
        Statement::ShowColumns { show_options, .. } => {
            if let Some(name) = show_columns_table(show_options) {
                classify_table_keys([table_keys_of(name)])
            } else {
                GateTargets::ListsObjects
            }
        }
        // Every other kind names no table the gate could check: it is a
        // listing, never "no tables".
        _ => GateTargets::ListsObjects,
    }
}

/// [`TableKeys`] for one `ObjectName` — the two keys the gate's
/// classification reads.
fn table_keys_of(name: &ObjectName) -> TableKeys {
    TableKeys::from_parts(&object_name_parts(name))
}

/// The Iceberg metadata-table suffixes `Trino`'s Iceberg connector exposes
/// (Trino 484, "Metadata tables"): `$properties`, `$history`,
/// `$metadata_log_entries`, `$snapshots`, `$manifests` and
/// `$all_manifests`, `$partitions`, `$files`, `$entries` and `$all_entries`,
/// `$refs`.
///
/// The list is closed on purpose: a suffix outside it is
/// [`GateTargets::UnknownMetadata`], not a table this guard guesses about
/// (`SEC-98`, AGENTS.md principle 3).
const METADATA_TABLE_SUFFIXES: [&str; 11] = [
    "properties",
    "history",
    "metadata_log_entries",
    "snapshots",
    "manifests",
    "all_manifests",
    "partitions",
    "files",
    "entries",
    "all_entries",
    "refs",
];

/// One table reference, as the tenant gate reads it.
enum GateName {
    /// A real table to gate — a plain name, or a metadata table's base.
    Table(String),
    /// A catalog's own metadata object — see [`GateTargets::CatalogMetadata`].
    CatalogMetadata(String),
    /// A `$` suffix this guard does not know — see
    /// [`GateTargets::UnknownMetadata`].
    UnknownMetadata(String),
}

/// Classify every table a query names, with the same collector the policy
/// rewrite uses (`AGENTS.md` rule 4) plus the metadata rules `SEC-98` adds.
///
/// The first refusal in sorted order decides the statement, so the same
/// statement always answers the same way: `HashSet` iteration order is not
/// stable, and a refusal sentence that changed between two runs would be
/// an oracle of its own.
fn classify_table_keys(keys: impl IntoIterator<Item = TableKeys>) -> GateTargets {
    let mut keys: Vec<TableKeys> = keys.into_iter().collect();
    keys.sort_by(|a, b| a.short.cmp(&b.short).then_with(|| a.full.cmp(&b.full)));
    let mut tables = Vec::new();
    for key in &keys {
        match gate_name(key) {
            GateName::Table(name) => tables.push(name),
            GateName::CatalogMetadata(table) => {
                return GateTargets::CatalogMetadata { table };
            }
            GateName::UnknownMetadata(table) => {
                return GateTargets::UnknownMetadata { table };
            }
        }
    }
    GateTargets::Tables(tables)
}

/// How the gate reads one table reference.
///
/// A metadata table is its base table: `bronze.orders$files`,
/// `iceberg.bronze."orders$partitions"` and a `VERSION AS OF` query on
/// either all gate `bronze.orders`, because reading the metadata of a table
/// is reading that table (`SEC-98`, QA `LH-ADM-18-01`). A catalog's own
/// metadata is recognised before the suffix rule: `information_schema` and
/// the `system` schemas hold no tenant's table but every tenant's names.
fn gate_name(key: &TableKeys) -> GateName {
    if is_catalog_metadata(&key.full) {
        return GateName::CatalogMetadata(key.short.clone());
    }
    let short = &key.short;
    let (schema, table) = match short.rsplit_once('.') {
        Some((schema, table)) => (Some(schema), table),
        None => (None, short.as_str()),
    };
    let Some((base, suffix)) = table.split_once('$') else {
        return GateName::Table(short.clone());
    };
    if base.is_empty() || !METADATA_TABLE_SUFFIXES.contains(&suffix) {
        return GateName::UnknownMetadata(short.clone());
    }
    GateName::Table(match schema {
        Some(schema) => format!("{schema}.{base}"),
        None => base.to_owned(),
    })
}

/// Whether the full dotted name reads a catalog's own metadata rather than
/// a table a tenant can own.
///
/// The short key drops a leading catalog, so the catalog is read from
/// `full`: `system.metadata.*` and `system.jdbc.*` are Trino's system
/// catalog, `jmx.*` its JMX catalog, and `<catalog>.information_schema.*`
/// and `<catalog>.system.*` the connector's own metadata schema.
fn is_catalog_metadata(full: &str) -> bool {
    let parts: Vec<&str> = full.split('.').collect();
    match parts.as_slice() {
        // `schema.table`: `information_schema` is the metadata schema of the
        // catalog the statement is run in.
        [schema, _table] => matches!(*schema, "information_schema"),
        // `catalog.schema.table`: the catalog itself, or the connector's
        // `information_schema`/`system` schema.
        [catalog, schema, _table, ..] => {
            matches!(*catalog, "system" | "jmx")
                || matches!(*schema, "information_schema" | "system")
        }
        _ => false,
    }
}

/// The table a `SHOW COLUMNS` statement names, when it names one.
///
/// `SHOW COLUMNS FROM tbl` and `SHOW COLUMNS FROM db.tbl` name a table.
/// `SHOW COLUMNS IN DATABASE db` and `IN SCHEMA db` name a database or a
/// schema, and `SHOW COLUMNS` alone names nothing: the statement then
/// lists the columns of every table it can see, so there is no table to
/// gate and the caller must treat it as a listing.
fn show_columns_table(show_options: &sqlparser::ast::ShowStatementOptions) -> Option<&ObjectName> {
    let show_in = show_options.show_in.as_ref()?;
    let name = show_in.parent_name.as_ref()?;
    match &show_in.parent_type {
        None | Some(sqlparser::ast::ShowStatementInParentType::Table) => Some(name),
        // A DATABASE or a SCHEMA: the name is not a table.
        _ => None,
    }
}

/// Replaces every literal of a statement with a `?` placeholder.
/// [`literal_free_form`].
struct LiteralMasker;

impl sqlparser::ast::VisitorMut for LiteralMasker {
    type Break = Infallible;

    fn pre_visit_value(
        &mut self,
        value: &mut sqlparser::ast::ValueWithSpan,
    ) -> ControlFlow<Infallible> {
        // `NULL` carries no information about a person; every other value
        // (strings, numbers, booleans, dates) can.
        if !matches!(value.value, sqlparser::ast::Value::Null) {
            value.value = sqlparser::ast::Value::Placeholder("?".to_owned());
        }
        ControlFlow::Continue(())
    }
}

/// `sql` with every literal replaced by `?`, printed back from its parse
/// (`DATA-15` F2): `WHERE id = 42 AND name IN ('a', 'b')` becomes
/// `WHERE id = ? AND name IN (?, ?)`, so two runs of one query that differ
/// only in their values have one form, and the form can be shown to
/// people who must not see the values (a customer id, a name). Comments
/// are dropped by the parse. `None` when `sql` does not parse under
/// `dialect`: the caller leaves that query out rather than show its text.
#[must_use]
pub fn literal_free_form(sql: &str, dialect: &dyn Dialect) -> Option<String> {
    let mut statements = Parser::parse_sql(dialect, sql).ok()?;
    for stmt in &mut statements {
        let _: ControlFlow<Infallible> = sqlparser::ast::VisitMut::visit(stmt, &mut LiteralMasker);
    }
    Some(
        statements
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; "),
    )
}

/// Collects the last part of every column-like identifier of a statement.
/// [`identifiers_used`].
struct IdentCollector {
    found: HashSet<String>,
}

impl Visitor for IdentCollector {
    type Break = Infallible;

    fn pre_visit_expr(&mut self, expr: &sqlparser::ast::Expr) -> ControlFlow<Infallible> {
        use sqlparser::ast::Expr;
        match expr {
            Expr::Identifier(ident) => {
                self.found.insert(ident.value.to_ascii_lowercase());
            }
            Expr::CompoundIdentifier(parts) => {
                if let Some(last) = parts.last() {
                    self.found.insert(last.value.to_ascii_lowercase());
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

/// Every identifier `sql` uses as an expression (a column, or an alias used
/// like one), lower-cased and reduced to its last part, so `o.amount` is
/// `amount` (`DATA-15` F2, column popularity). Table names are not
/// expressions and are not included; a name in `USING (...)` is not an
/// expression either and is missed. `None` when `sql` does not parse under
/// `dialect`.
#[must_use]
pub fn identifiers_used(sql: &str, dialect: &dyn Dialect) -> Option<HashSet<String>> {
    let statements = Parser::parse_sql(dialect, sql).ok()?;
    let mut collector = IdentCollector {
        found: HashSet::new(),
    };
    for stmt in &statements {
        let _: ControlFlow<Infallible> = stmt.visit(&mut collector);
    }
    Some(collector.found)
}

/// What a statement reads or calls that its table names do not show
/// (`BI-4` B review P-B1, P-S1). See [`reads_beyond_tables`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BeyondTables {
    /// A clock or random function: the answer changes with no change to any
    /// table (`now`, `today`, `rand*`, `generateUUID*`, ...).
    pub clock_or_random: bool,
    /// Data read through a name no `FROM`/`JOIN` factor carries: a
    /// `dictGet*`/`joinGet*` call, or `IN <table>`.
    pub outside_from: bool,
}

/// The functions whose value is not a function of the tables: lower-cased
/// exact names; the `rand` and `generateuuid` families are matched by prefix
/// in [`is_clock_or_random_function`].
const CLOCK_FUNCTIONS: &[&str] = &[
    "now",
    "now64",
    "nowinblock",
    "nowinblock64",
    "today",
    "yesterday",
    "current_date",
    "current_time",
    "current_timestamp",
    "localtime",
    "localtimestamp",
    "currentdate",
    "uuid",
    "uptime",
];

/// Whether `name` (any case, last segment) is a clock or random function.
/// The prefixes keep a variant this list missed (`randCanonical`,
/// `randomString`, `generateUUIDv4`, `generateSnowflakeID`) from slipping
/// through; a false positive only shortens a result's life.
fn is_clock_or_random_function(name: &str) -> bool {
    let last = name.rsplit('.').next().unwrap_or(name).to_ascii_lowercase();
    CLOCK_FUNCTIONS.contains(&last.as_str())
        || last.starts_with("rand")
        || last.starts_with("generateuuid")
        || last.starts_with("generatesnowflake")
}

struct BeyondTablesFinder {
    found: BeyondTables,
}

impl Visitor for BeyondTablesFinder {
    type Break = Infallible;

    fn pre_visit_expr(&mut self, expr: &sqlparser::ast::Expr) -> ControlFlow<Infallible> {
        use sqlparser::ast::Expr;
        match expr {
            Expr::Function(f) => {
                let name = f.name.to_string();
                if is_clock_or_random_function(&name) {
                    self.found.clock_or_random = true;
                }
                if is_dict_or_join_function(&name) {
                    self.found.outside_from = true;
                }
            }
            // `x IN tbl` names a table without a table factor; `x IN (a)` with
            // a column is caught too, which only shortens a result's life.
            Expr::InList { list, .. }
                if matches!(
                    list.as_slice(),
                    [Expr::Identifier(_) | Expr::CompoundIdentifier(_)]
                ) =>
            {
                self.found.outside_from = true;
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

/// Whether `sql` calls a clock or random function, or reads data through a
/// name no table factor carries (`dictGet*`/`joinGet*`, `IN <table>`), so the
/// table fingerprint cannot vouch for its result. A statement that does not
/// parse answers both `true` (nothing can be said, so nothing is trusted).
#[must_use]
pub fn reads_beyond_tables(sql: &str, dialect: &dyn Dialect) -> BeyondTables {
    let Ok(statements) = Parser::parse_sql(dialect, sql) else {
        return BeyondTables {
            clock_or_random: true,
            outside_from: true,
        };
    };
    let mut finder = BeyondTablesFinder {
        found: BeyondTables::default(),
    };
    for stmt in &statements {
        let _: ControlFlow<Infallible> = stmt.visit(&mut finder);
    }
    finder.found
}

struct QuotedIdentChecker<'a, S> {
    known: &'a HashSet<String, S>,
    has_unknown: bool,
}

impl<S: std::hash::BuildHasher> Visitor for QuotedIdentChecker<'_, S> {
    type Break = ();

    fn pre_visit_ident(&mut self, ident: &sqlparser::ast::Ident) -> ControlFlow<Self::Break> {
        if ident.quote_style.is_some() && !self.known.contains(&ident.value.to_ascii_lowercase()) {
            self.has_unknown = true;
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }
}

/// Checks whether `sql` contains any quoted identifier whose name is not in `known`.
// PR #106 review R1 BLOCKER 6
#[must_use]
pub fn has_unknown_quoted_identifier<S: std::hash::BuildHasher>(
    sql: &str,
    known: &HashSet<String, S>,
) -> bool {
    use sqlparser::dialect::{ClickHouseDialect, GenericDialect};
    let check = |dialect: &dyn Dialect| {
        if let Ok(statements) = Parser::parse_sql(dialect, sql) {
            let mut checker = QuotedIdentChecker {
                known,
                has_unknown: false,
            };
            for stmt in &statements {
                if stmt.visit(&mut checker).is_break() {
                    return true;
                }
            }
        }
        false
    };
    check(&ClickHouseDialect {}) || check(&GenericDialect {})
}

/// `query.body`'s own top-level `FROM` clause, unwrapping a
/// parenthesized `SetExpr::Query` (`(SELECT ... )` around a whole
/// query body, distinct from a derived-table subquery — both cases are
/// already separately present in [`all_queries`]'s flat list) and a
/// `SetExpr::SetOperation` (`UNION`/`EXCEPT`/`INTERSECT`)'s two sides,
/// so a `UNION` branch's own `FROM` is reached even though it has no
/// separate [`Query`] node of its own (a `SetExpr::SetOperation` side
/// is a `SetExpr`, not a boxed `Query`).
fn top_level_table_with_joins(query: &Query) -> Vec<&sqlparser::ast::TableWithJoins> {
    fn from_set_expr(expr: &sqlparser::ast::SetExpr) -> Vec<&sqlparser::ast::TableWithJoins> {
        match expr {
            sqlparser::ast::SetExpr::Select(select) => select.from.iter().collect(),
            sqlparser::ast::SetExpr::SetOperation { left, right, .. } => {
                let mut out = from_set_expr(left);
                out.extend(from_set_expr(right));
                out
            }
            // SetExpr::Query is a parenthesized query body; its own
            // Query node is separately present in `all_queries`'s flat
            // list (pre_visit_query fires for it too), so it is not
            // walked again here.
            _ => Vec::new(),
        }
    }
    from_set_expr(&query.body)
}

/// The lone identifier of a single-part `ObjectName`, AS WRITTEN — exact
/// case, no quote-style stripping beyond what `sqlparser` already does.
/// `None` for a qualified name (which is never a CTE reference).
///
/// SEC-73: this is deliberately NOT [`object_name_parts`], which lowercases
/// every part so canonical table keys (`"bronze.orders"`) bind on both
/// `ClickHouse` and `Trino`. CTE names are different: `ClickHouse` matches
/// them by exact case, so the CTE-exclusion check must use the raw spelling.
fn single_part_as_written(name: &ObjectName) -> Option<&str> {
    let [ObjectNamePart::Identifier(ident)] = name.0.as_slice() else {
        return None;
    };
    Some(&ident.value)
}

/// Records `factor`'s own canonical table name into `out`, when it is
/// an ordinary `TableFactor::Table` naming a real table (not a
/// table-function call — `args.is_some()` — which WS7 item B5 classifies
/// and refuses separately, and not a bare name matching a CTE alias
/// exactly, case included — SEC-73).
/// Does NOT recurse into `TableFactor::Derived`'s subquery or
/// `TableFactor::NestedJoin`'s inner joins beyond one level of
/// unwrapping — both are reachable through [`all_queries`]/this same
/// function being called again for the nested/derived query's own
/// top-level `FROM`, so a second, deeper recursion here would only
/// duplicate (harmlessly, into the same `HashSet`) work already done.
fn collect_table_factor_keys(
    factor: &TableFactor,
    ctes: &HashSet<String>,
    out: &mut HashSet<TableKeys>,
) {
    match factor {
        TableFactor::Table { name, args, .. } => {
            if args.is_some() {
                return;
            }
            // SEC-73: compare the bare name AS WRITTEN against the CTE
            // names (also collected as written). `object_name_parts`
            // lowercases every part for canonical table keys — using it
            // here used to make `WITH T AS (...) FROM t` look like a CTE
            // reference when ClickHouse reads a real table `t`.
            if single_part_as_written(name).is_some_and(|part| ctes.contains(part)) {
                return; // a CTE reference, not a real table
            }
            let parts = object_name_parts(name);
            out.insert(TableKeys::from_parts(&parts));
        }
        TableFactor::NestedJoin {
            table_with_joins, ..
        } => {
            collect_table_factor_keys(&table_with_joins.relation, ctes, out);
            for join in &table_with_joins.joins {
                collect_table_factor_keys(&join.relation, ctes, out);
            }
        }
        // TableFactor::Derived's own subquery is a Query node already
        // present in `all_queries`'s flat list — its tables are found
        // when `referenced_tables` processes THAT entry, not here.
        _ => {}
    }
}

/// `"schema.table"`, dropping a leading catalog part when three parts
/// are given (`lake.serving.mart_x` / Trino's `iceberg.serving.mart_x`
/// both canonicalize to `serving.mart_x`) and leaving a bare one-part
/// name as-is.
///
/// A quoted part containing a dot is split first. `ClickHouse`'s
/// `DataLakeCatalog` engine exposes an Iceberg table as ONE identifier
/// named `namespace.table` inside a catalog database —
/// ``icecat_x.`bronze.orders` `` — which must reach the same key as the
/// same table read through Trino (`iceberg.bronze.orders`), or a policy
/// authored for `bronze.orders` would bind on one engine and silently not
/// on the other. Splitting can only ever make a name MORE likely to match
/// a governed key, never less: a governed table whose real columns then
/// cannot be resolved is refused (`UnprovableSubstitution`), not passed.
pub(crate) fn canonicalize(parts: &[String]) -> String {
    let parts: Vec<&str> = parts.iter().flat_map(|p| p.split('.')).collect();
    match parts.len() {
        0 => String::new(),
        1 => parts[0].to_owned(),
        2 => parts.join("."),
        _ => parts[parts.len() - 2..].join("."),
    }
}

/// The full lowercased dotted name of a table, including its leading
/// catalog when the query wrote one (`BI-44` slice 2). For one- and two-part
/// names this is the same as [`canonicalize`], so an authored two-part policy
/// still binds to every catalog's table of that name; a three-part policy
/// binds to its own catalog and no other. A quoted part containing a dot is
/// split first, matching [`canonicalize`]'s rule.
pub(crate) fn canonicalize_full(parts: &[String]) -> String {
    parts
        .iter()
        .flat_map(|p| p.split('.'))
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>()
        .join(".")
}

/// The historical lookup key of an already-canonical dotted name: the last
/// two segments. Used when a three-part authored policy needs its table's
/// real columns resolved, which live under the schema/table pair.
pub(crate) fn short_key_of(table: &str) -> String {
    let parts: Vec<&str> = table.split('.').collect();
    if parts.len() > 2 {
        parts[parts.len() - 2..].join(".")
    } else {
        table.to_owned()
    }
}

/// The catalog name `Trino` reads Iceberg tables under (`iceberg.bronze.<t>`).
const TRINO_ICEBERG_CATALOG: &str = "iceberg";

/// Rewrites `bronze.<t>` to the engine's own Iceberg name (`QS-19`).
struct BronzeShortNames<'a> {
    engine: Engine,
    /// `ICEBERG_QUERY_DB`, the `ClickHouse` database that exposes the Iceberg
    /// catalog; `None` when the deployment has none.
    iceberg_db: Option<&'a str>,
    rewrote: bool,
}

impl sqlparser::ast::VisitorMut for BronzeShortNames<'_> {
    type Break = Infallible;

    fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<Infallible> {
        let TableFactor::Table {
            name, args: None, ..
        } = factor
        else {
            return ControlFlow::Continue(());
        };
        let [
            ObjectNamePart::Identifier(schema),
            ObjectNamePart::Identifier(table),
        ] = name.0.as_slice()
        else {
            return ControlFlow::Continue(());
        };
        if !schema.value.eq_ignore_ascii_case("bronze") {
            return ControlFlow::Continue(());
        }
        let table = table.clone();
        let parts = match self.engine {
            Engine::Trino => vec![
                SqlIdent::new(TRINO_ICEBERG_CATALOG),
                SqlIdent::new("bronze"),
                table,
            ],
            Engine::ClickHouse => {
                let Some(db) = self.iceberg_db else {
                    return ControlFlow::Continue(());
                };
                // `ClickHouse` exposes an Iceberg table as one identifier
                // named `namespace.table` inside the catalog database.
                vec![
                    SqlIdent::new(db),
                    SqlIdent::with_quote('`', format!("bronze.{}", table.value)),
                ]
            }
        };
        name.0 = parts.into_iter().map(ObjectNamePart::Identifier).collect();
        self.rewrote = true;
        ControlFlow::Continue(())
    }
}

/// `QS-19` (`LH-UX-9-04`): the Catalog calls a Bronze table `bronze.<t>`, a
/// name neither engine runs (`Trino` has no session catalog; `ClickHouse` has
/// no database `bronze`). A two-part table reference whose schema is `bronze`
/// (any case, quoted or not) becomes the engine's own Iceberg name:
/// `iceberg.bronze.<t>` on `Trino`, ``<ICEBERG_QUERY_DB>.`bronze.<t>` `` on
/// `ClickHouse`.
///
/// It goes through the parsed statement, never a string replace, and runs
/// BEFORE the tenant gate and the policy rewrite so both see the name they
/// see for the full spelling: [`canonicalize`] gives `bronze.<t>` for all
/// three. Only `bronze` is rewritten; a CTE or an alias named `bronze` is a
/// single part or a column qualifier, never a two-part `FROM` name.
///
/// `None` means the statement is unchanged: it does not parse (the policy
/// rewrite refuses it later with its own answer), it names no such table, or
/// the engine is `ClickHouse` and `iceberg_db` is not configured (no name to
/// rewrite to, so the engine's own refusal stands).
#[must_use]
pub fn expand_bronze_short_names(
    sql: &str,
    engine: Engine,
    iceberg_db: Option<&str>,
) -> Option<String> {
    match engine {
        Engine::Trino => expand_bronze_with(sql, &TrinoDialect::default(), engine, iceberg_db),
        Engine::ClickHouse => expand_bronze_with(
            sql,
            &sqlparser::dialect::ClickHouseDialect {},
            engine,
            iceberg_db,
        ),
    }
}

fn expand_bronze_with(
    sql: &str,
    dialect: &dyn Dialect,
    engine: Engine,
    iceberg_db: Option<&str>,
) -> Option<String> {
    let mut statements = Parser::parse_sql(dialect, sql).ok()?;
    let mut visitor = BronzeShortNames {
        engine,
        iceberg_db,
        rewrote: false,
    };
    for stmt in &mut statements {
        let _: ControlFlow<Infallible> = sqlparser::ast::VisitMut::visit(stmt, &mut visitor);
    }
    if !visitor.rewrote {
        return None;
    }
    // The statement is printed again, so a literal is re-encoded as the
    // policy rewrite does (see `ReEncodeLiterals`).
    if dialect.supports_string_literal_backslash_escape() {
        for stmt in &mut statements {
            let _ = sqlparser::ast::VisitMut::visit(stmt, &mut ReEncodeLiterals);
        }
    }
    Some(
        statements
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; "),
    )
}

/// `DATA-15` F2: the literal-free form of a query and the identifiers it
/// uses, which the asset page's usage figures are built from.
#[cfg(test)]
mod usage_forms {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use sqlparser::dialect::ClickHouseDialect;

    use super::{identifiers_used, literal_free_form};

    #[test]
    fn literals_of_every_kind_become_placeholders() {
        let form = literal_free_form(
            "SELECT * FROM silver.orders WHERE name = 'Rina' AND id = 42 AND city IN (1, 2)",
            &ClickHouseDialect {},
        )
        .unwrap();
        assert_eq!(
            form,
            "SELECT * FROM silver.orders WHERE name = ? AND id = ? AND city IN (?, ?)"
        );
        assert!(!form.contains("Rina") && !form.contains("42"));
    }

    #[test]
    fn two_queries_that_differ_only_in_their_values_have_one_form() {
        let a = literal_free_form("SELECT id FROM t WHERE x = 'a'", &ClickHouseDialect {});
        let b = literal_free_form("SELECT id FROM t WHERE x = 'b'", &ClickHouseDialect {});
        assert_eq!(a, b);
        assert!(a.is_some());
    }

    #[test]
    fn sql_that_does_not_parse_has_no_form() {
        assert_eq!(
            literal_free_form("orders, please", &ClickHouseDialect {}),
            None
        );
    }

    #[test]
    fn identifiers_are_lowercased_and_reduced_to_their_last_part() {
        let used = identifiers_used(
            "SELECT o.Amount, id FROM silver.orders o WHERE o.status = 'x' ORDER BY id",
            &ClickHouseDialect {},
        )
        .unwrap();
        let mut used: Vec<String> = used.into_iter().collect();
        used.sort();
        assert_eq!(used, vec!["amount", "id", "status"]);
    }
}

#[cfg(test)]
mod bronze_short_names {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use sqlparser::dialect::ClickHouseDialect;

    use super::{Engine, TrinoDialect, expand_bronze_short_names, referenced_table_keys};

    fn trino(sql: &str) -> Option<String> {
        expand_bronze_short_names(sql, Engine::Trino, None)
    }

    fn clickhouse(sql: &str) -> Option<String> {
        expand_bronze_short_names(sql, Engine::ClickHouse, Some("icecat_api"))
    }

    /// `QS-19`: the Catalog's name runs on `Trino` as `iceberg.bronze.<t>`.
    #[test]
    fn a_short_bronze_name_becomes_the_trino_iceberg_name() {
        let out = trino("select * from bronze.t").unwrap();
        assert_eq!(out, "SELECT * FROM iceberg.bronze.t");
    }

    /// `QS-19`: and on `ClickHouse` as the catalog database's one identifier.
    #[test]
    fn a_short_bronze_name_becomes_the_clickhouse_iceberg_name() {
        let out = clickhouse("select * from bronze.t").unwrap();
        assert_eq!(out, "SELECT * FROM icecat_api.`bronze.t`");
    }

    #[test]
    fn the_schema_is_matched_in_any_case_and_quoted_or_not() {
        assert_eq!(
            trino("SELECT * FROM BRONZE.t").unwrap(),
            "SELECT * FROM iceberg.bronze.t"
        );
        assert_eq!(
            trino("SELECT * FROM \"bronze\".\"t\"").unwrap(),
            "SELECT * FROM iceberg.bronze.\"t\""
        );
        assert_eq!(
            clickhouse("SELECT * FROM BRONZE.t").unwrap(),
            "SELECT * FROM icecat_api.`bronze.t`"
        );
        assert_eq!(
            clickhouse("SELECT * FROM `bronze`.`t`").unwrap(),
            "SELECT * FROM icecat_api.`bronze.t`"
        );
    }

    /// A reference in a join, a subquery or a CTE body is reached too, and
    /// its alias is kept.
    #[test]
    fn a_short_name_in_a_join_a_subquery_and_a_cte_is_rewritten_with_its_alias() {
        let out = trino(
            "WITH c AS (SELECT id FROM bronze.a) \
             SELECT * FROM c JOIN bronze.b AS b ON c.id = b.id \
             WHERE b.id IN (SELECT id FROM bronze.d)",
        )
        .unwrap();
        assert!(out.contains("FROM iceberg.bronze.a"), "{out}");
        assert!(out.contains("JOIN iceberg.bronze.b AS b"), "{out}");
        assert!(out.contains("FROM iceberg.bronze.d"), "{out}");
    }

    #[test]
    fn silver_a_full_name_and_a_cte_named_bronze_are_not_rewritten() {
        for sql in [
            "SELECT * FROM silver.t",
            "SELECT * FROM iceberg.bronze.t",
            "SELECT * FROM icecat_api.`bronze.t`",
            "SELECT * FROM `bronze.t`",
            "WITH bronze AS (SELECT 1 AS t) SELECT t FROM bronze",
            "SELECT bronze.t FROM x AS bronze",
        ] {
            assert_eq!(trino(sql), None, "trino: {sql}");
            assert_eq!(clickhouse(sql), None, "clickhouse: {sql}");
        }
    }

    /// With no `ICEBERG_QUERY_DB` there is no `ClickHouse` name to rewrite to,
    /// and a statement that does not parse is left to the policy rewrite.
    #[test]
    fn nothing_is_rewritten_without_a_clickhouse_catalog_database_or_a_parse() {
        assert_eq!(
            expand_bronze_short_names("SELECT * FROM bronze.t", Engine::ClickHouse, None),
            None
        );
        assert_eq!(trino("orders, please"), None);
    }

    /// The gate and the policies bind on the same key for the short name,
    /// the full Trino name and the `ClickHouse` name.
    #[test]
    fn the_rewritten_name_binds_the_same_policy_key_as_every_spelling() {
        let short = |sql: &str| {
            referenced_table_keys(sql, &ClickHouseDialect {})
                .unwrap()
                .into_iter()
                .map(|k| k.short)
                .collect::<Vec<_>>()
        };
        let before = short("SELECT * FROM bronze.t");
        assert_eq!(before, vec!["bronze.t".to_owned()]);
        assert_eq!(
            short(&clickhouse("SELECT * FROM bronze.t").unwrap()),
            before
        );
        let trino_keys = referenced_table_keys(
            &trino("SELECT * FROM bronze.t").unwrap(),
            &TrinoDialect::default(),
        )
        .unwrap()
        .into_iter()
        .map(|k| k.short)
        .collect::<Vec<_>>();
        assert_eq!(trino_keys, before);
    }

    /// A backslash literal survives the second print.
    #[test]
    fn a_literal_with_a_backslash_survives_the_rewrite() {
        let out = clickhouse("SELECT * FROM bronze.t WHERE c = 'a\\\\b'").unwrap();
        assert!(out.contains("'a\\\\b'"), "{out}");
    }
}

#[cfg(test)]
mod table_resolution {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use sqlparser::dialect::ClickHouseDialect;

    use super::referenced_tables;

    #[test]
    fn finds_a_plain_table() {
        let tables =
            referenced_tables("SELECT * FROM serving.mart_x", &ClickHouseDialect {}).unwrap();
        assert_eq!(tables, vec!["serving.mart_x".to_owned()]);
    }

    #[test]
    fn normalizes_backtick_and_catalog_qualification_to_the_same_canonical_name() {
        for sql in [
            "SELECT * FROM serving.mart_x",
            "SELECT * FROM `serving`.`mart_x`",
            "SELECT * FROM lake.serving.mart_x", // 3-part ClickHouse-style
            "SELECT * FROM iceberg.serving.mart_x", // Trino catalog-qualified
        ] {
            let tables = referenced_tables(sql, &ClickHouseDialect {}).unwrap();
            assert!(
                tables.contains(&"serving.mart_x".to_owned()),
                "sql={sql} tables={tables:?}"
            );
        }
    }

    /// A `DataLakeCatalog` read and a Trino read of the same Iceberg
    /// table must bind the same policy key.
    #[test]
    fn a_data_lake_catalog_table_canonicalizes_like_its_trino_name() {
        for sql in [
            "SELECT * FROM iceberg.bronze.orders",      // Trino
            "SELECT * FROM icecat_api.`bronze.orders`", // ClickHouse DataLakeCatalog
            "SELECT * FROM `icecat_api`.`bronze.orders`",
            "SELECT * FROM `bronze.orders`", // unqualified, current database
            "SELECT * FROM icecat_api.`Bronze.Orders`",
        ] {
            let tables = referenced_tables(sql, &ClickHouseDialect {}).unwrap();
            assert_eq!(tables, vec!["bronze.orders".to_owned()], "sql={sql}");
        }
    }

    #[test]
    fn finds_tables_inside_a_cte_and_does_not_treat_the_cte_name_as_a_real_table() {
        let sql = "WITH recent AS (SELECT id FROM silver.orders_enriched) SELECT * FROM recent";
        let tables = referenced_tables(sql, &ClickHouseDialect {}).unwrap();
        assert_eq!(tables, vec!["silver.orders_enriched".to_owned()]);
    }

    /// SEC-73: `ClickHouse` matches a `WITH` name by exact case (BLD-1 part 1
    /// D6a / review R2-B1), so a bare reference that differs only in case
    /// is a REAL table in the connection's database. It must be reported,
    /// gated and rewritten rather than silently dropped as a CTE.
    #[test]
    fn a_bare_name_differing_from_a_cte_only_in_case_is_a_real_table() {
        for dialect in [
            &sqlparser::dialect::ClickHouseDialect {} as &dyn sqlparser::dialect::Dialect,
            &sqlparser::dialect::GenericDialect {},
            &super::TrinoDialect::default(),
        ] {
            // `t` is not `T`: a real table, not the CTE.
            assert_eq!(
                referenced_tables("WITH T AS (SELECT 1) SELECT * FROM t", dialect),
                Some(vec!["t".to_owned()]),
                "a differently-cased bare name must not be dropped"
            );
            // Same case in both places: still the CTE, still excluded.
            assert_eq!(
                referenced_tables("WITH T AS (SELECT 1) SELECT * FROM T", dialect),
                Some(Vec::new())
            );
            assert_eq!(
                referenced_tables("WITH t AS (SELECT 1) SELECT * FROM t", dialect),
                Some(Vec::new())
            );
            // The ordinary, lower-case CTE over a real table is unchanged.
            assert_eq!(
                referenced_tables(
                    "WITH recent AS (SELECT id FROM silver.orders_enriched) SELECT * FROM recent",
                    dialect
                ),
                Some(vec!["silver.orders_enriched".to_owned()])
            );
        }
    }

    /// SEC-73: the exact-case check uses the name AS WRITTEN, including
    /// quoting, and only ever applies to a single-part (unqualified) name.
    #[test]
    fn cte_matching_is_exact_case_for_quoted_names_and_not_for_qualified_names() {
        let dialect = ClickHouseDialect {};
        // A quoted `T` is still the exact name "T" to ClickHouse, so `t`
        // is a different, real table.
        assert_eq!(
            referenced_tables("WITH `T` AS (SELECT 1) SELECT * FROM t", &dialect),
            Some(vec!["t".to_owned()])
        );
        // `` `T` `` matches the CTE's own exact-case name.
        assert_eq!(
            referenced_tables("WITH `T` AS (SELECT 1) SELECT * FROM `T`", &dialect),
            Some(Vec::new())
        );
        // A qualified name is never a CTE reference, whatever its case.
        assert_eq!(
            referenced_tables("WITH T AS (SELECT 1) SELECT * FROM x.t", &dialect),
            Some(vec!["x.t".to_owned()])
        );
        // Canonical table keys stay lower-cased; only the CTE-exclusion
        // comparison uses the raw spelling.
        assert_eq!(
            referenced_tables("WITH t AS (SELECT 1) SELECT * FROM x.T", &dialect),
            Some(vec!["x.t".to_owned()])
        );
    }

    /// SEC-73: a differently-cased reference is a real table at any depth —
    /// a derived table, a CTE body, a nested CTE's body, or a `UNION` branch.
    #[test]
    fn a_mixed_case_cte_does_not_hide_a_real_table_at_any_depth() {
        let dialect = ClickHouseDialect {};
        for sql in [
            "WITH T AS (SELECT 1) SELECT * FROM (SELECT * FROM t) s",
            "WITH T AS (SELECT 1), U AS (SELECT * FROM t) SELECT * FROM T",
            "WITH T AS (WITH U AS (SELECT 1) SELECT * FROM t) SELECT * FROM T",
            "WITH T AS (SELECT 1) SELECT * FROM t UNION ALL SELECT * FROM T",
            "WITH T AS (SELECT 1) SELECT (SELECT max(id) FROM t) AS m FROM T",
        ] {
            assert_eq!(
                referenced_tables(sql, &dialect),
                Some(vec!["t".to_owned()]),
                "sql={sql}"
            );
        }
    }

    #[test]
    fn finds_tables_inside_from_where_and_select_subqueries() {
        let sql = "SELECT (SELECT max(id) FROM silver.a) AS m FROM silver.b \
                   WHERE id IN (SELECT id FROM silver.c)";
        let mut tables = referenced_tables(sql, &ClickHouseDialect {}).unwrap();
        tables.sort();
        assert_eq!(
            tables,
            vec![
                "silver.a".to_owned(),
                "silver.b".to_owned(),
                "silver.c".to_owned()
            ]
        );
    }

    #[test]
    fn finds_tables_on_both_sides_of_a_union() {
        let sql = "SELECT id FROM silver.a UNION ALL SELECT id FROM silver.b";
        let mut tables = referenced_tables(sql, &ClickHouseDialect {}).unwrap();
        tables.sort();
        assert_eq!(tables, vec!["silver.a".to_owned(), "silver.b".to_owned()]);
    }

    #[test]
    fn finds_every_joined_table_including_a_self_join_twice() {
        let sql =
            "SELECT * FROM silver.a JOIN silver.b ON a.id = b.id LEFT JOIN silver.c ON a.id = c.id";
        let mut tables = referenced_tables(sql, &ClickHouseDialect {}).unwrap();
        tables.sort();
        assert_eq!(
            tables,
            vec![
                "silver.a".to_owned(),
                "silver.b".to_owned(),
                "silver.c".to_owned()
            ]
        );

        // A self-join names the SAME canonical table twice, at two
        // distinct AST positions — referenced_tables (a set) collapses
        // that to one canonical name, but WS7 item B3's MUTATING walk
        // (unlike this read-only one) visits and substitutes both
        // TableFactor nodes independently, proven by its own
        // `self_join` test, not this one.
        let self_join =
            "SELECT a.id FROM silver.customers a JOIN silver.customers b ON a.email = b.email";
        assert_eq!(
            referenced_tables(self_join, &ClickHouseDialect {}).unwrap(),
            vec!["silver.customers".to_owned()]
        );
    }
}

/// The tenant gate's view of a statement: the tables it names, or that it
/// lists objects without naming one table.
#[cfg(test)]
mod gate_targets {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use sqlparser::dialect::{ClickHouseDialect, Dialect, GenericDialect};

    use super::{GateTargets, TrinoDialect};

    /// The Iceberg metadata-table suffixes the guard reads (`SEC-98`).
    const METADATA_SUFFIXES: [&str; 11] = [
        "properties",
        "history",
        "metadata_log_entries",
        "snapshots",
        "manifests",
        "all_manifests",
        "partitions",
        "files",
        "entries",
        "all_entries",
        "refs",
    ];

    /// The two dialects the API reads SQL with.
    fn dialects() -> Vec<Box<dyn Dialect>> {
        vec![Box::new(ClickHouseDialect {}), Box::new(GenericDialect {})]
    }

    #[test]
    fn describe_parses_to_its_table_in_both_dialects() {
        for sql in ["DESCRIBE bronze.orders", "DESC bronze.orders"] {
            for dialect in dialects() {
                assert_eq!(
                    super::gate_targets(sql, dialect.as_ref()),
                    Some(GateTargets::Tables(vec!["bronze.orders".to_owned()])),
                    "sql={sql}"
                );
            }
        }
    }

    #[test]
    fn show_columns_gates_the_table_it_names_in_both_dialects() {
        for dialect in dialects() {
            assert_eq!(
                super::gate_targets("SHOW COLUMNS FROM bronze.orders", dialect.as_ref()),
                Some(GateTargets::Tables(vec!["bronze.orders".to_owned()]))
            );
        }
    }

    #[test]
    fn show_columns_gates_an_unqualified_table_name_in_both_dialects() {
        for dialect in dialects() {
            assert_eq!(
                super::gate_targets("SHOW COLUMNS FROM orders", dialect.as_ref()),
                Some(GateTargets::Tables(vec!["orders".to_owned()]))
            );
        }
    }

    #[test]
    fn show_tables_and_show_databases_list_objects_without_naming_a_table() {
        // The database of `SHOW TABLES FROM bronze` is not a table: a
        // listing names no table the gate could check.
        for sql in [
            "SHOW TABLES",
            "SHOW TABLES FROM bronze",
            "SHOW DATABASES",
            "SHOW SCHEMAS",
        ] {
            for dialect in dialects() {
                assert_eq!(
                    super::gate_targets(sql, dialect.as_ref()),
                    Some(GateTargets::ListsObjects),
                    "sql={sql}"
                );
            }
        }
    }

    #[test]
    fn a_query_still_yields_its_referenced_tables() {
        for dialect in dialects() {
            assert_eq!(
                super::gate_targets("SELECT * FROM bronze.orders", dialect.as_ref()),
                Some(GateTargets::Tables(vec!["bronze.orders".to_owned()]))
            );
            // A CTE's own name is not a table.
            assert_eq!(
                super::gate_targets(
                    "WITH orders AS (SELECT 1) SELECT * FROM orders",
                    dialect.as_ref()
                ),
                Some(GateTargets::Tables(vec![]))
            );
        }
    }

    /// SEC-73: the gate shares the collector, so a bare name that differs
    /// from a `WITH` name only in case is still a gate target — otherwise a
    /// restricted principal could read `t` in the connection's database
    /// with no gate and no mask.
    #[test]
    fn a_mixed_case_cte_does_not_hide_a_bare_table_from_the_gate() {
        for dialect in dialects() {
            assert_eq!(
                super::gate_targets("WITH T AS (SELECT 1) SELECT * FROM t", dialect.as_ref()),
                Some(GateTargets::Tables(vec!["t".to_owned()]))
            );
            assert_eq!(
                super::gate_targets("WITH T AS (SELECT 1) SELECT * FROM T", dialect.as_ref()),
                Some(GateTargets::Tables(vec![]))
            );
            assert_eq!(
                super::gate_targets("WITH t AS (SELECT 1) SELECT * FROM t", dialect.as_ref()),
                Some(GateTargets::Tables(vec![]))
            );
        }
    }

    #[test]
    fn explain_recurses_into_the_statement_it_explains() {
        for dialect in dialects() {
            assert_eq!(
                super::gate_targets("EXPLAIN SELECT * FROM bronze.orders", dialect.as_ref()),
                Some(GateTargets::Tables(vec!["bronze.orders".to_owned()]))
            );
        }
    }

    #[test]
    fn explain_describe_does_not_parse_so_the_gate_sees_nothing() {
        for dialect in dialects() {
            assert_eq!(
                super::gate_targets("EXPLAIN DESCRIBE bronze.orders", dialect.as_ref()),
                None
            );
        }
    }

    #[test]
    fn two_statements_fail_closed_when_one_lists_objects() {
        for dialect in dialects() {
            assert_eq!(
                super::gate_targets("SELECT 1; SHOW TABLES", dialect.as_ref()),
                Some(GateTargets::ListsObjects)
            );
            assert_eq!(
                super::gate_targets("SELECT * FROM a; SELECT * FROM b", dialect.as_ref()),
                Some(GateTargets::Tables(vec!["a".to_owned(), "b".to_owned()]))
            );
        }
    }

    #[test]
    fn sql_that_does_not_parse_has_no_gate_targets() {
        for dialect in dialects() {
            assert_eq!(super::gate_targets("SELECT !?", dialect.as_ref()), None);
        }
    }

    /// `SEC-98` (QA `LH-ADM-18-01`): reading a table's Iceberg metadata is
    /// reading that table, so the gate checks the base table for every
    /// suffix Trino exposes. Otherwise the metadata name looks like an
    /// unclaimed table and the catalog's own tenant — who may not read
    /// another tenant's upload — reads its `$files`/`$partitions`/… rows.
    #[test]
    fn a_metadata_table_gates_its_base_table_for_every_suffix() {
        for suffix in METADATA_SUFFIXES {
            for sql in [
                format!("SELECT * FROM iceberg.bronze.\"orders${suffix}\""),
                format!("SELECT * FROM \"iceberg\".\"bronze\".\"orders${suffix}\""),
            ] {
                for dialect in dialects() {
                    assert_eq!(
                        super::gate_targets(&sql, dialect.as_ref()),
                        Some(GateTargets::Tables(vec!["bronze.orders".to_owned()])),
                        "sql={sql}"
                    );
                }
            }
            // Trino reads `$` as an identifier character, so the reported
            // QA shape (`qa_adm18_b$files`) needs no quotes there; the
            // ClickHouse dialect does not, which is why the quoted form
            // above is the one both dialects read.
            let unquoted = format!("SELECT * FROM iceberg.bronze.orders${suffix}");
            assert_eq!(
                super::gate_targets(&unquoted, &TrinoDialect::default()),
                Some(GateTargets::Tables(vec!["bronze.orders".to_owned()])),
                "sql={unquoted}"
            );
        }
    }

    /// The quoted forms name the same base table, and so do `DESCRIBE` and
    /// `SHOW COLUMNS`, `SEC-98`: a metadata read through another statement
    /// kind is still the same table's metadata.
    #[test]
    fn a_quoted_or_described_metadata_table_still_gates_its_base() {
        for dialect in dialects() {
            assert_eq!(
                super::gate_targets(
                    "SELECT * FROM iceberg.bronze.\"orders$partitions\"",
                    dialect.as_ref()
                ),
                Some(GateTargets::Tables(vec!["bronze.orders".to_owned()]))
            );
            assert_eq!(
                super::gate_targets("DESCRIBE iceberg.bronze.\"orders$files\"", dialect.as_ref()),
                Some(GateTargets::Tables(vec!["bronze.orders".to_owned()]))
            );
            assert_eq!(
                super::gate_targets(
                    "SHOW COLUMNS FROM iceberg.bronze.\"orders$snapshots\"",
                    dialect.as_ref()
                ),
                Some(GateTargets::Tables(vec!["bronze.orders".to_owned()]))
            );
        }
    }

    /// `DATA-21` D2's `VERSION AS OF` form is parsed by
    /// [`TrinoDialect`], and the version a metadata read names does not
    /// change which table it reads (`SEC-98`).
    #[test]
    fn a_metadata_table_for_a_past_version_gates_its_base() {
        for sql in [
            "SELECT * FROM iceberg.bronze.\"orders$files\" VERSION AS OF 12",
            "SELECT * FROM iceberg.bronze.\"orders$snapshots\" FOR VERSION AS OF 12",
        ] {
            let normalized = super::normalize_past_version_clause(sql).expect("a version id");
            assert_eq!(
                super::gate_targets(&normalized, &TrinoDialect::default()),
                Some(GateTargets::Tables(vec!["bronze.orders".to_owned()])),
                "sql={sql}"
            );
        }
    }

    /// `SEC-98`: a `$` suffix outside the list is refused for every caller.
    /// The guard cannot prove what such a name reads, so it does not hand it
    /// to the table-by-table check as if it were a plain table.
    #[test]
    fn an_unknown_metadata_suffix_is_refused() {
        for (sql, table) in [
            (
                "SELECT * FROM iceberg.bronze.\"orders$bogus\"",
                "bronze.orders$bogus",
            ),
            ("SELECT * FROM iceberg.bronze.\"orders$\"", "bronze.orders$"),
            (
                "SELECT * FROM iceberg.bronze.\"orders$files$history\"",
                "bronze.orders$files$history",
            ),
        ] {
            for dialect in dialects() {
                assert_eq!(
                    super::gate_targets(sql, dialect.as_ref()),
                    Some(GateTargets::UnknownMetadata {
                        table: table.to_owned()
                    }),
                    "sql={sql}"
                );
            }
        }
    }

    /// `SEC-98`: a catalog's own metadata lists every tenant's schema, table
    /// and column names, so the guard reports it instead of treating it as an
    /// unclaimed table. `information_schema` (two- or three-part) and Trino's
    /// `system`/`jmx` catalogs and per-catalog `system` schema are the
    /// shapes.
    #[test]
    fn a_catalogs_own_metadata_is_reported_not_gated_as_a_table() {
        for (sql, table) in [
            (
                "SELECT table_name FROM iceberg.information_schema.tables",
                "information_schema.tables",
            ),
            (
                "SELECT column_name FROM iceberg.information_schema.columns",
                "information_schema.columns",
            ),
            (
                "SELECT schema_name FROM iceberg.information_schema.schemata",
                "information_schema.schemata",
            ),
            (
                "SELECT * FROM information_schema.tables",
                "information_schema.tables",
            ),
            (
                "SELECT * FROM iceberg.system.iceberg_tables",
                "system.iceberg_tables",
            ),
            ("SELECT * FROM system.jdbc.tables", "jdbc.tables"),
            (
                "SELECT * FROM system.metadata.table_comments",
                "metadata.table_comments",
            ),
        ] {
            for dialect in dialects() {
                assert_eq!(
                    super::gate_targets(sql, dialect.as_ref()),
                    Some(GateTargets::CatalogMetadata {
                        table: table.to_owned()
                    }),
                    "sql={sql}"
                );
            }
        }
    }

    /// The rule did not widen: a plain table is still its own name, and a
    /// `$` outside the table part is not a metadata suffix.
    #[test]
    fn a_plain_table_is_still_its_own_name() {
        for dialect in dialects() {
            assert_eq!(
                super::gate_targets("SELECT * FROM bronze.orders", dialect.as_ref()),
                Some(GateTargets::Tables(vec!["bronze.orders".to_owned()]))
            );
            assert_eq!(
                super::gate_targets("SELECT * FROM bronze.\"a$b\".orders", dialect.as_ref()),
                Some(GateTargets::Tables(vec!["a$b.orders".to_owned()]))
            );
        }
    }
}

use std::collections::HashMap;

use sqlparser::ast::{
    BinaryOperator, CastKind, DataType, Expr, Function, FunctionArg, FunctionArgExpr,
    FunctionArgumentList, FunctionArguments, Ident as SqlIdent, ObjectName, ObjectNamePart,
    SelectItem, SetExpr, Statement, TableAlias, TableVersion, UnaryOperator, Value, ValueWithSpan,
};

/// The engine a statement is written for.
///
/// `DATA-21` D1: ONE rewrite, engine-aware. The same obligations
/// (the same mask, the same row filter) are written in the engine's own
/// SQL, so the derived table a governed read is rewritten into runs on
/// both engines:
///
/// - `ClickHouse`: backtick identifiers, `replaceRegexpOne(toString(..))`
///   masking, `toString`/`toDate` row-filter functions.
/// - `Trino`: double-quoted identifiers, a `CASE` masking form, and
///   `CAST(.. AS varchar)`/`CAST(.. AS date)` row-filter functions.
///
/// The `ClickHouse` output is byte for byte what it was before this
/// argument existed — many tests match its exact text — so every
/// `ClickHouse` caller passes [`Engine::ClickHouse`] and gets the old
/// string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    /// `ClickHouse`: the engine this module was written for.
    ClickHouse,
    /// `Trino`: the engine `DATA-21` added.
    Trino,
}

impl Engine {
    /// The engine a request names. Every name other than `"trino"` is
    /// `ClickHouse` — the default the run route uses when the request
    /// names no engine at all — so an unknown name can never reach the
    /// `Trino` rewrite by accident.
    #[must_use]
    pub fn from_name(name: &str) -> Self {
        if name == "trino" {
            Self::Trino
        } else {
            Self::ClickHouse
        }
    }
}

/// `Trino`'s SQL dialect: `GenericDialect` with table versioning on.
///
/// `DATA-21` D2: `sqlparser` reads a table version (`VERSION AS OF 12`)
/// only in a dialect whose `supports_table_versioning()` is true, and
/// `GenericDialect`'s is not — so `Trino`'s own past-version clause
/// could not be parsed at all. This newtype is `GenericDialect` in
/// every other respect: every method it does not override below is the
/// one `GenericDialect` uses, and [`Dialect::dialect`] answers
/// `GenericDialect`'s own type id, so `sqlparser`'s own
/// `dialect_of!(.. is GenericDialect)` checks keep answering what they
/// answer today.
///
/// The one other override is the identifier quote: `Trino` quotes an
/// identifier with `"`, and `GenericDialect` names none.
///
/// The delegation below is mechanical, and it is complete for
/// `sqlparser` 0.63: a later `sqlparser` that gives `GenericDialect` a
/// new override needs that name added here, or this dialect keeps the
/// trait's default for it — the one thing a reader of this file has to
/// check when the crate is upgraded.
#[allow(
    dead_code,
    reason = "only the module's own tests read it until DATA-21 S1-T3 wires the \
              route to it; the library target keeps it reachable"
)]
#[derive(Debug, Default, Clone, Copy)]
pub struct TrinoDialect {
    inner: sqlparser::dialect::GenericDialect,
}

/// Writes the [`Dialect`] methods that only answer `true` or `false`
/// and delegate to the wrapped [`sqlparser::dialect::GenericDialect`].
macro_rules! delegate_to_generic {
    ($($method:ident),* $(,)?) => {
        $(
            fn $method(&self) -> bool {
                self.inner.$method()
            }
        )*
    };
}

/// The same, for the methods that take the character they are asked
/// about.
macro_rules! delegate_char_to_generic {
    ($($method:ident),* $(,)?) => {
        $(
            fn $method(&self, ch: char) -> bool {
                self.inner.$method(ch)
            }
        )*
    };
}

impl Dialect for TrinoDialect {
    /// `GenericDialect`'s own type id, so `sqlparser`'s dialect checks
    /// (`dialect_of!(.. is GenericDialect)`) answer exactly what they
    /// answer for a `GenericDialect`.
    fn dialect(&self) -> std::any::TypeId {
        std::any::TypeId::of::<sqlparser::dialect::GenericDialect>()
    }

    /// The one thing `DATA-21` D2 needs: a table version is read.
    fn supports_table_versioning(&self) -> bool {
        true
    }

    /// `Trino` quotes an identifier with `"`.
    fn identifier_quote_style(&self, _identifier: &str) -> Option<char> {
        Some('"')
    }

    delegate_char_to_generic!(
        is_delimited_identifier_start,
        is_identifier_start,
        is_identifier_part,
    );

    delegate_to_generic!(
        supports_unicode_string_literal,
        supports_partition_by_after_order_by,
        supports_array_join_syntax,
        supports_group_by_expr,
        supports_group_by_with_modifier,
        supports_left_associative_joins_without_parens,
        supports_connect_by,
        supports_match_recognize,
        supports_pipe_operator,
        supports_start_transaction_modifier,
        supports_window_function_null_treatment_arg,
        supports_dictionary_syntax,
        supports_window_clause_named_window_reference,
        supports_parenthesized_set_variables,
        supports_select_wildcard_except,
        support_map_literal_syntax,
        allow_extract_custom,
        allow_extract_single_quotes,
        supports_extract_comma_syntax,
        supports_create_view_comment_syntax,
        supports_parens_around_table_factor,
        supports_values_as_table_factor,
        supports_create_index_with_clause,
        supports_explain_with_utility_options,
        supports_exclude_constraint,
        supports_limit_comma,
        supports_update_order_by,
        supports_from_first_select,
        supports_projection_trailing_commas,
        supports_asc_desc_in_column_definition,
        supports_try_convert,
        supports_bitwise_shift_operators,
        supports_comment_on,
        supports_load_extension,
        supports_named_fn_args_with_assignment_operator,
        supports_struct_literal,
        supports_empty_projections,
        supports_nested_comments,
        supports_multiline_comment_hints,
        supports_user_host_grantee,
        supports_string_escape_constant,
        supports_array_typedef_with_brackets,
        supports_match_against,
        supports_set_names,
        supports_comma_separated_set_assignments,
        supports_filter_during_aggregation,
        supports_select_wildcard_exclude,
        supports_data_type_signed_suffix,
        supports_interval_options,
        supports_quote_delimited_string,
        supports_select_wildcard_replace,
        supports_select_wildcard_ilike,
        supports_select_wildcard_rename,
        supports_optimize_table,
        supports_install,
        supports_detach,
        supports_prewhere,
        supports_with_fill,
        supports_limit_by,
        supports_interpolate,
        supports_settings,
        supports_select_format,
        supports_comment_optimizer_hint,
        supports_constraint_keyword_without_name,
        supports_key_column_option,
        supports_comma_separated_trim,
        supports_cte_without_as,
        supports_select_item_multi_column_alias,
        supports_xml_expressions,
        supports_aliased_function_args,
    );
}

/// One past-version clause found in a statement.
struct PastVersionClause {
    /// The byte range of the `FOR` word in front of the clause, when
    /// the statement wrote `Trino`'s own form.
    for_range: Option<(usize, usize)>,
    /// The byte offset where the clause's `VERSION` word starts.
    version_start: usize,
    /// The clause's own text — the version id.
    id: String,
}

impl PastVersionClause {
    /// Whether the clause names a version id — a plain integer, the only
    /// thing `DATA-21` D2 accepts.
    fn is_version_id(&self) -> bool {
        !self.id.is_empty() && self.id.chars().all(|c| c.is_ascii_digit())
    }
}

/// The statement as `sqlparser` reads it: `Trino`'s `FOR VERSION AS OF
/// <id>` becomes the `VERSION AS OF <id>` form `sqlparser` parses
/// (`DATA-21` D2).
///
/// The pass is a TOKEN pass, not a text search: the same words inside a
/// string literal, a quoted identifier or a comment are not a clause.
/// Only an integer version id is accepted — a clause that names
/// anything else is refused here, before the statement is parsed.
///
/// # Errors
/// [`RewriteError::InvalidPastVersion`] when a past-version clause does
/// not name a version id.
#[allow(
    dead_code,
    reason = "only the module's own tests read it until DATA-21 S1-T3 wires the \
              route to it; the library target keeps it reachable"
)]
pub fn normalize_past_version_clause(sql: &str) -> Result<String, RewriteError> {
    let clauses = past_version_clauses(sql);
    if clauses.is_empty() {
        return Ok(sql.to_owned());
    }
    if clauses.iter().any(|clause| !clause.is_version_id()) {
        return Err(RewriteError::InvalidPastVersion);
    }
    let mut out = sql.to_owned();
    // The clauses are removed from the last one backwards, so the
    // offsets of the ones before it stay valid.
    for clause in clauses.iter().rev() {
        if let Some((for_start, _)) = clause.for_range {
            // The `FOR` word and the space after it: what is left is
            // the `VERSION AS OF <id>` the parser reads.
            out.replace_range(for_start..clause.version_start, "");
        }
    }
    Ok(out)
}

/// The statement as `Trino` reads it: the `VERSION AS OF <id>` form
/// `sqlparser` prints becomes `FOR VERSION AS OF <id>` again
/// (`DATA-21` D2).
///
/// A clause that does not name a version id is left alone — it never
/// came from a version this module accepted, and `Trino` will say so.
#[must_use]
#[allow(
    dead_code,
    reason = "only the module's own tests read it until DATA-21 S1-T3 wires the \
              route to it; the library target keeps it reachable"
)]
pub fn denormalize_past_version_clause(sql: &str) -> String {
    let clauses = past_version_clauses(sql);
    if clauses.is_empty() {
        return sql.to_owned();
    }
    let mut out = sql.to_owned();
    // The clauses are rewritten from the last one backwards, so the
    // offsets of the ones before it stay valid.
    for clause in clauses.iter().rev() {
        if clause.for_range.is_none() && clause.is_version_id() {
            out.insert_str(clause.version_start, "FOR ");
        }
    }
    out
}

/// Every `VERSION AS OF <id>` run in `sql`, with the `FOR` word in front
/// of it when the statement wrote `Trino`'s own form.
///
/// A tokenizer failure answers with no clause at all: the statement then
/// does not parse either, and is refused further up — never guessed at.
fn past_version_clauses(sql: &str) -> Vec<PastVersionClause> {
    use sqlparser::tokenizer::{Token, TokenWithSpan, Tokenizer};

    let Ok(tokens) =
        Tokenizer::new(&sqlparser::dialect::GenericDialect {}, sql).tokenize_with_location()
    else {
        return Vec::new();
    };
    // Whitespace carries no meaning between the words; every other
    // token (a comment, a comma) breaks a run of keywords.
    let significant: Vec<&TokenWithSpan> = tokens
        .iter()
        .filter(|token| !matches!(token.token, Token::Whitespace(_)))
        .collect();
    let mut out = Vec::new();
    for (index, token) in significant.iter().enumerate() {
        if keyword_word(token).as_deref() != Some("VERSION") {
            continue;
        }
        let Some(as_token) = significant.get(index + 1) else {
            continue;
        };
        if keyword_word(as_token).as_deref() != Some("AS") {
            continue;
        }
        let Some(of_token) = significant.get(index + 2) else {
            continue;
        };
        if keyword_word(of_token).as_deref() != Some("OF") {
            continue;
        }
        let Some(id_token) = significant.get(index + 3) else {
            continue;
        };
        let Token::Number(id, _) = &id_token.token else {
            continue;
        };
        let Some(version_start) = byte_offset_of(sql, &token.span.start) else {
            continue;
        };
        let for_range = index.checked_sub(1).and_then(|before| {
            let word = keyword_word(significant[before])?;
            if word != "FOR" {
                return None;
            }
            let start = byte_offset_of(sql, &significant[before].span.start)?;
            let end = byte_offset_of(sql, &significant[before].span.end)?;
            Some((start, end))
        });
        out.push(PastVersionClause {
            for_range,
            version_start,
            id: id.clone(),
        });
    }
    out
}

/// The upper-cased text of a keyword token — `None` for anything that
/// is not an unquoted word, so a quoted identifier never reads as a
/// keyword.
fn keyword_word(token: &sqlparser::tokenizer::TokenWithSpan) -> Option<String> {
    match &token.token {
        sqlparser::tokenizer::Token::Word(word) if word.quote_style.is_none() => {
            Some(word.value.to_ascii_uppercase())
        }
        _ => None,
    }
}

/// The byte offset of a `sqlparser` [`sqlparser::tokenizer::Location`] —
/// a line and a column, the column counted in characters from the line's
/// start — in `sql`. `None` when the location is not in `sql` at all.
fn byte_offset_of(sql: &str, location: &sqlparser::tokenizer::Location) -> Option<usize> {
    let mut line_start = 0usize;
    for _ in 1..location.line {
        let newline = sql.get(line_start..)?.find('\n')?;
        line_start += newline + 1;
    }
    let line = sql.get(line_start..)?;
    let line = &line[..line.find('\n').unwrap_or(line.len())];
    let column = usize::try_from(location.column.checked_sub(1)?).ok()?;
    let mut offset = line_start;
    for (index, ch) in line.chars().enumerate() {
        if index == column {
            return Some(offset);
        }
        offset += ch.len_utf8();
    }
    (column == line.chars().count()).then_some(offset)
}

/// Reasons this module refuses to rewrite a statement. Every variant is
/// an explicit refusal, never a silent pass-through (WS7 plan, Hard
/// Requirement 2) — a caller that receives an `Err` must not forward
/// the original, unrewritten SQL to `ClickHouse` in its place.
#[derive(Debug, thiserror::Error)]
pub enum RewriteError {
    /// `sql` did not parse under the configured dialect at all — this
    /// module cannot prove the statement touches no governed table, so
    /// it refuses rather than assume it is safe.
    #[error("statement did not parse under the configured SQL dialect")]
    Unparseable,
    /// A governed table's obligations could not be turned into a safe
    /// rewrite — most commonly `real_columns: None` (WS7 item B3's own
    /// `refuses_when_the_real_column_list_is_unknown` test), but also
    /// the fail-closed backstop in [`substitute_governed_tables`]: a
    /// table this function proved (via [`referenced_tables`]) is
    /// touched SOMEWHERE in the statement, yet was never substituted by
    /// the mutating pass — a shape the mutating walk does not (yet)
    /// descend into, refused rather than returned half-protected.
    #[error("cannot prove the rewrite is safe for table `{table}`")]
    UnprovableSubstitution {
        /// The governed table's own canonical `"schema.table"` name.
        table: String,
    },
    /// An authored row filter is not a real, validated expression —
    /// WS7 item B4 formalizes the exact grammar this rejects.
    #[error("invalid row filter: {reason}")]
    InvalidRowFilter {
        /// The specific problem found in the filter text.
        reason: String,
    },
    /// A table-function call (`FROM name(...)`) is not on the (empty)
    /// table-function allowlist — see [`ALLOWED_TABLE_FUNCTIONS`].
    #[error("table function `{name}` is not permitted in a governed query")]
    TableFunctionDenied {
        /// The called function's own name, as written in the query.
        name: String,
    },
    /// A sensitive `system.*` table was read without `audit:read` — see
    /// [`SENSITIVE_SYSTEM_TABLES`].
    #[error("reading `{table}` requires the audit:read permission")]
    SensitiveSystemTable {
        /// The sensitive table's canonical `"schema.table"` name.
        table: String,
    },
    /// An internal console object was read from user SQL — see
    /// [`INTERNAL_CONSOLE_TABLE_PREFIXES`]. Refused for EVERY principal,
    /// with no `audit:read`/`*:*` exception (unlike the system-table
    /// variant above): these tables hold other users' transcripts and
    /// definitions and are read only by the server's own console paths.
    #[error("this table is internal to the console and cannot be queried")]
    ConsoleInternalTable {
        /// The internal object's canonical `"schema.table"` name.
        table: String,
    },
    /// A `dictGet*`/`joinGet*` family call was found while the calling
    /// principal has ANY authored obligation anywhere — see
    /// [`is_dict_or_join_function`]'s own doc comment for why the whole
    /// family is refused rather than traced to a specific dictionary.
    #[error("`{name}` is not permitted for a principal with any authored obligation")]
    DictOrJoinFunctionDenied {
        /// The called function's own name, as written in the query.
        name: String,
    },
    /// A view whose own defining query reads a governed table was
    /// found — refused rather than inlined or itself substituted (WS7
    /// plan, Hard Requirement 4).
    #[error("view `{view}` reads a governed table and cannot be rewritten safely")]
    ViewOverGovernedTable {
        /// The view's own canonical `"schema.table"` name.
        view: String,
    },
    /// A past-version clause that does not name a version id —
    /// `DATA-21` D2: only an integer snapshot id is accepted. `Trino`'s
    /// own `FOR TIMESTAMP AS OF` names no id at all, and no engine has a
    /// timestamp form.
    #[error("a past version is selected by its version id")]
    InvalidPastVersion,
}

/// Real column list + obligations for one governed table.
/// `real_columns: None` means the caller could not determine the
/// table's real columns — substitution refuses rather than guess which
/// columns to project (`RewriteError::UnprovableSubstitution`).
#[derive(Debug, Clone)]
pub struct TableObligations {
    /// Columns to mask on read.
    pub mask: Vec<String>,
    /// A row-filter expression, already authored and (at authoring
    /// time, `policy_engine::PolicyCondition`) roughly shaped, but
    /// re-validated here through [`validate_row_filter_expr`] before
    /// ever reaching SQL text — never trusted as a raw string.
    pub row_filter: Option<String>,
    /// The table's real, ordered column list, or `None` when the
    /// caller could not resolve it (refuses rather than guesses).
    pub real_columns: Option<Vec<String>>,
}

/// The calling principal's own id/tenant ids, expanded into a row
/// filter's two closed placeholders (WS7 item B4, M3) — threaded from the
/// real `Principal` in Phase C, never read from anywhere else, so a
/// placeholder can never expand to anyone but the actual caller.
#[derive(Debug, Clone, Default)]
pub struct PlaceholderValues {
    /// Expansion for `__principal_id__`.
    pub principal_id: Option<String>,
    /// Expansion for `__principal_tenant_ids__`.
    pub principal_tenant_ids: Vec<String>,
}

impl PlaceholderValues {
    /// No placeholder values available — used by a caller with no
    /// principal context (WS7 item A5's policy-preview route, which has no
    /// real query-time principal to expand `__principal_id__`/
    /// `__principal_tenant_ids__` from, and tests).
    #[must_use]
    pub fn none() -> Self {
        Self::default()
    }
}

/// Bare identifier naming the calling principal's own id — valid
/// anywhere an ordinary column identifier is valid.
pub const PRINCIPAL_ID_PLACEHOLDER: &str = "__principal_id__";
/// Bare identifier naming the calling principal's tenant ids — valid
/// ONLY as the sole element of an `IN (...)` list.
pub const PRINCIPAL_TENANT_IDS_PLACEHOLDER: &str = "__principal_tenant_ids__";
/// Functions a row filter may call. Anything else is refused — a row
/// filter is a closed grammar, not general SQL (WS7 plan, Hard
/// Requirement 2).
///
/// `DATA-21` D1: the same names are read on both engines, but `Trino`
/// spells two of them differently (`toString`/`toDate` become
/// `CAST(.. AS varchar)`/`CAST(.. AS date)` — see
/// [`translate_row_filter_for_trino`]). Every other function is refused
/// on `Trino` too, with a message that names it.
pub const ALLOWED_ROW_FILTER_FUNCTIONS: &[&str] = &["lower", "upper", "tostring", "todate"];

/// Operator tokens a row filter may use, spelled as the filter writes them:
/// the comparisons, `AND`/`OR`, the arithmetic of `+ - * / %`, and unary
/// `NOT`. [`is_allowed_binary_operator`] and [`validate_unary_op`] both read
/// this same list, and `GET /api/governance/row-filter-grammar` (`WEB-8` S2
/// T8, D8) serves it, so the console's help line cannot drift from what the
/// validator accepts. Not a second copy: this is the one definition the
/// validator itself uses.
pub const ALLOWED_ROW_FILTER_OPERATORS: &[&str] = &[
    "=", "<>", "<", "<=", ">", ">=", "AND", "OR", "+", "-", "*", "/", "%", "NOT",
];

/// The other forms a row filter may take, spelled as the filter writes them
/// (`WEB-8` S2 review round 1, S2). These are **shapes**, match arms in
/// [`validate_expr_shape`] rather than a list it tests membership in — so
/// this constant is not what makes them pass. It names them for
/// `GET /api/governance/row-filter-grammar`, and that route's test feeds one
/// filter per name back to [`validate_row_filter_expr`] on both
/// [`Engine::ClickHouse`] and [`Engine::Trino`], which is what ties the list
/// to the match arms. The forms here are the only ones beyond the operators'
/// two comparisons: `NOT LIKE`, `NOT ILIKE`, `NOT BETWEEN` and `NOT IN`
/// stay accepted through the same arms.
pub const ALLOWED_ROW_FILTER_FORMS: &[&str] =
    &["LIKE", "ILIKE", "BETWEEN", "IN", "IS NULL", "IS NOT NULL"];

/// The one entry point WS7 item B6 calls. Parses `sql`, and for EVERY
/// `TableFactor::Table` this module can reach — any `FROM`, any
/// `JOIN`'s relation, inside a CTE's own body, inside each `UNION`
/// branch, inside a derived-table subquery, inside a `WHERE`/`HAVING`/
/// `SELECT`-list subquery — whose canonicalized name has an entry in
/// `obligations`, replaces that node with a derived table masking/
/// filtering it. A canonicalized name absent from `obligations`
/// (including a CTE's own alias, matched by exact case and so never
/// looked up — see [`referenced_tables`]'s own doc comment, SEC-73, for
/// why that is safe) is left completely untouched.
///
/// `engine` says which engine's SQL the derived table is written in
/// (`DATA-21` D1): the same obligations, the engine's own identifiers
/// and functions. `Engine::ClickHouse` produces byte for byte the text
/// this function produced before the argument existed.
///
/// After the mutating pass, this function re-checks: every table
/// [`referenced_tables`] (an exhaustive, `Visit`-based read-only walk —
/// WS7 item B2) proves is touched SOMEWHERE in `sql` AND has an
/// `obligations` entry must also appear in the set of tables the
/// mutating pass actually substituted. The mutating pass's own
/// recursion into expression positions (`WHERE`/`HAVING`/`SELECT`-list
/// subqueries, function arguments) is broad but not exhaustively
/// enumerated over every `Expr` variant; this backstop is what makes
/// the whole function sound regardless — a governed table hiding in a
/// shape the mutating walk does not descend into is refused
/// (`RewriteError::UnprovableSubstitution`), never silently returned
/// unprotected.
///
/// # Errors
/// [`RewriteError::Unparseable`] if `sql` does not parse;
/// [`RewriteError::UnprovableSubstitution`] if a governed table's
/// `real_columns` is `None`, its masked/filtered projection fails to
/// re-parse, or the post-substitution backstop finds a governed table
/// the mutating pass never reached.
#[allow(
    clippy::implicit_hasher,
    reason = "this crate never builds a HashMap<String, TableObligations> with a \
              non-default hasher; generalizing over BuildHasher adds a type \
              parameter to every caller for a capability nothing here uses"
)]
pub fn substitute_governed_tables(
    sql: &str,
    dialect: &dyn Dialect,
    engine: Engine,
    obligations: &HashMap<String, TableObligations>,
    placeholders: &PlaceholderValues,
) -> Result<String, RewriteError> {
    let mut statements = Parser::parse_sql(dialect, sql).map_err(|_| RewriteError::Unparseable)?;
    let touched = referenced_tables(sql, dialect).ok_or(RewriteError::Unparseable)?;
    let mut substituted = HashSet::new();
    // `SEC` review finding from BI-18·A: the statement is re-serialised below
    // with `Display`, which is not a faithful encoder for a literal in a
    // backslash dialect (see `ReEncodeLiterals`). Re-encoding the literals
    // the caller wrote, before anything else is inserted, makes a literal's
    // value survive the rewrite unchanged.
    if dialect.supports_string_literal_backslash_escape() {
        for stmt in &mut statements {
            let _ = sqlparser::ast::VisitMut::visit(stmt, &mut ReEncodeLiterals);
        }
    }
    for stmt in &mut statements {
        substitute_in_statement(
            stmt,
            dialect,
            engine,
            obligations,
            placeholders,
            &mut substituted,
        )?;
    }
    for table in &touched {
        if obligations.contains_key(table) && !substituted.contains(table) {
            return Err(RewriteError::UnprovableSubstitution {
                table: table.clone(),
            });
        }
    }
    Ok(statements
        .iter()
        .map(Statement::to_string)
        .collect::<Vec<_>>()
        .join("; "))
}

/// Re-encodes every single-quoted literal of the parsed caller statement
/// into the form this dialect decodes back to the same value: `\\` for a
/// backslash and `\'` for a quote.
///
/// `Display` on a string literal is not an encoder for a backslash dialect:
/// it writes the decoded text back, doubling a quote only when it judges the
/// quote "not already escaped" (a quote after a backslash, or next to
/// another quote, is left alone), and never re-escapes a backslash. Handing
/// it text in which every quote is already preceded by its own backslash
/// makes that heuristic a no-op, so the output is exactly this encoding.
struct ReEncodeLiterals;

impl sqlparser::ast::VisitorMut for ReEncodeLiterals {
    type Break = ();

    fn post_visit_value(&mut self, value: &mut ValueWithSpan) -> std::ops::ControlFlow<()> {
        if let Value::SingleQuotedString(text) = &mut value.value
            && text.contains(['\\', '\''])
        {
            *text = text.replace('\\', "\\\\").replace('\'', "\\'");
        }
        std::ops::ControlFlow::Continue(())
    }
}

fn substitute_in_statement(
    stmt: &mut Statement,
    dialect: &dyn Dialect,
    engine: Engine,
    obligations: &HashMap<String, TableObligations>,
    placeholders: &PlaceholderValues,
    substituted: &mut HashSet<String>,
) -> Result<(), RewriteError> {
    match stmt {
        Statement::Query(query) => substitute_in_query(
            query,
            dialect,
            engine,
            obligations,
            placeholders,
            substituted,
        ),
        Statement::Explain { statement, .. } => substitute_in_statement(
            statement,
            dialect,
            engine,
            obligations,
            placeholders,
            substituted,
        ),
        // Every other statement kind is handled by WS7 item B5's refusal
        // rules, which run before this function is reached — see Task
        // B6's `enforce`.
        _ => Ok(()),
    }
}

fn substitute_in_query(
    query: &mut Query,
    dialect: &dyn Dialect,
    engine: Engine,
    obligations: &HashMap<String, TableObligations>,
    placeholders: &PlaceholderValues,
    substituted: &mut HashSet<String>,
) -> Result<(), RewriteError> {
    if let Some(with) = &mut query.with {
        for cte in &mut with.cte_tables {
            // Substituted inside the CTE's own body — a later reference
            // to the CTE's own exact-case name never looks up
            // `obligations` at all (bare names never match a dotted
            // governed-table key; see `referenced_tables`'s doc comment,
            // SEC-73), so no separate CTE-name bookkeeping is needed
            // here either.
            substitute_in_query(
                &mut cte.query,
                dialect,
                engine,
                obligations,
                placeholders,
                substituted,
            )?;
        }
    }
    substitute_in_set_expr(
        &mut query.body,
        dialect,
        engine,
        obligations,
        placeholders,
        substituted,
    )
}

fn substitute_in_set_expr(
    expr: &mut SetExpr,
    dialect: &dyn Dialect,
    engine: Engine,
    obligations: &HashMap<String, TableObligations>,
    placeholders: &PlaceholderValues,
    substituted: &mut HashSet<String>,
) -> Result<(), RewriteError> {
    match expr {
        SetExpr::Select(select) => {
            for twj in &mut select.from {
                substitute_table_factor(
                    &mut twj.relation,
                    dialect,
                    engine,
                    obligations,
                    placeholders,
                    substituted,
                )?;
                for join in &mut twj.joins {
                    substitute_table_factor(
                        &mut join.relation,
                        dialect,
                        engine,
                        obligations,
                        placeholders,
                        substituted,
                    )?;
                }
            }
            if let Some(selection) = &mut select.selection {
                substitute_in_expr(
                    selection,
                    dialect,
                    engine,
                    obligations,
                    placeholders,
                    substituted,
                )?;
            }
            if let Some(having) = &mut select.having {
                substitute_in_expr(
                    having,
                    dialect,
                    engine,
                    obligations,
                    placeholders,
                    substituted,
                )?;
            }
            for item in &mut select.projection {
                substitute_in_select_item(
                    item,
                    dialect,
                    engine,
                    obligations,
                    placeholders,
                    substituted,
                )?;
            }
            Ok(())
        }
        SetExpr::Query(inner) => substitute_in_query(
            inner,
            dialect,
            engine,
            obligations,
            placeholders,
            substituted,
        ),
        SetExpr::SetOperation { left, right, .. } => {
            // Each UNION branch substituted independently.
            substitute_in_set_expr(
                left,
                dialect,
                engine,
                obligations,
                placeholders,
                substituted,
            )?;
            substitute_in_set_expr(
                right,
                dialect,
                engine,
                obligations,
                placeholders,
                substituted,
            )
        }
        SetExpr::Values(_)
        | SetExpr::Insert(_)
        | SetExpr::Update(_)
        | SetExpr::Delete(_)
        | SetExpr::Merge(_)
        | SetExpr::Table(_) => Ok(()),
    }
}

fn substitute_in_select_item(
    item: &mut SelectItem,
    dialect: &dyn Dialect,
    engine: Engine,
    obligations: &HashMap<String, TableObligations>,
    placeholders: &PlaceholderValues,
    substituted: &mut HashSet<String>,
) -> Result<(), RewriteError> {
    match item {
        SelectItem::UnnamedExpr(e)
        | SelectItem::ExprWithAlias { expr: e, .. }
        | SelectItem::ExprWithAliases { expr: e, .. } => {
            substitute_in_expr(e, dialect, engine, obligations, placeholders, substituted)
        }
        // A wildcard/qualified-wildcard selects from whatever the FROM
        // clause's own substitution already produced — no expression to
        // recurse into.
        _ => Ok(()),
    }
}

/// Recurses into the common `Expr` positions that can hold a nested
/// `Query` (a `WHERE`/`HAVING`/`SELECT`-list subquery, `IN (SELECT
/// ...)`, `EXISTS (...)`, a function argument), substituting any
/// governed table found inside. Not an exhaustive match over every
/// `Expr` variant — [`substitute_governed_tables`]'s own post-pass
/// backstop refuses the statement outright if a governed table turns
/// out to be reachable only through a shape this function does not
/// descend into, so an incomplete match here fails closed rather than
/// silently under-protecting.
#[allow(
    clippy::too_many_lines,
    reason = "one arm per expression position, each a short recursion; the engine \
              argument widened every recursive call past rustfmt's one-line call \
              width, and splitting the arms would scatter one rule (which \
              positions hold a nested query) across several functions"
)]
fn substitute_in_expr(
    expr: &mut Expr,
    dialect: &dyn Dialect,
    engine: Engine,
    obligations: &HashMap<String, TableObligations>,
    placeholders: &PlaceholderValues,
    substituted: &mut HashSet<String>,
) -> Result<(), RewriteError> {
    match expr {
        Expr::Subquery(q) | Expr::Exists { subquery: q, .. } => {
            substitute_in_query(q, dialect, engine, obligations, placeholders, substituted)
        }
        Expr::InSubquery {
            expr: inner,
            subquery,
            ..
        } => {
            substitute_in_expr(
                inner,
                dialect,
                engine,
                obligations,
                placeholders,
                substituted,
            )?;
            substitute_in_query(
                subquery,
                dialect,
                engine,
                obligations,
                placeholders,
                substituted,
            )
        }
        Expr::BinaryOp { left, right, .. } => {
            substitute_in_expr(
                left,
                dialect,
                engine,
                obligations,
                placeholders,
                substituted,
            )?;
            substitute_in_expr(
                right,
                dialect,
                engine,
                obligations,
                placeholders,
                substituted,
            )
        }
        Expr::UnaryOp { expr: inner, .. }
        | Expr::Nested(inner)
        | Expr::IsNull(inner)
        | Expr::IsNotNull(inner) => substitute_in_expr(
            inner,
            dialect,
            engine,
            obligations,
            placeholders,
            substituted,
        ),
        Expr::Between {
            expr: inner,
            low,
            high,
            ..
        } => {
            substitute_in_expr(
                inner,
                dialect,
                engine,
                obligations,
                placeholders,
                substituted,
            )?;
            substitute_in_expr(low, dialect, engine, obligations, placeholders, substituted)?;
            substitute_in_expr(
                high,
                dialect,
                engine,
                obligations,
                placeholders,
                substituted,
            )
        }
        Expr::Like {
            expr: inner,
            pattern,
            ..
        }
        | Expr::ILike {
            expr: inner,
            pattern,
            ..
        } => {
            substitute_in_expr(
                inner,
                dialect,
                engine,
                obligations,
                placeholders,
                substituted,
            )?;
            substitute_in_expr(
                pattern,
                dialect,
                engine,
                obligations,
                placeholders,
                substituted,
            )
        }
        Expr::InList {
            expr: inner, list, ..
        } => {
            substitute_in_expr(
                inner,
                dialect,
                engine,
                obligations,
                placeholders,
                substituted,
            )?;
            for item in list {
                substitute_in_expr(
                    item,
                    dialect,
                    engine,
                    obligations,
                    placeholders,
                    substituted,
                )?;
            }
            Ok(())
        }
        Expr::Function(f) => {
            substitute_in_function(f, dialect, engine, obligations, placeholders, substituted)
        }
        // A leaf (identifier, literal) or a composite this module does
        // not descend into — see this function's own doc comment on
        // the post-pass backstop.
        _ => Ok(()),
    }
}

fn substitute_in_function(
    f: &mut Function,
    dialect: &dyn Dialect,
    engine: Engine,
    obligations: &HashMap<String, TableObligations>,
    placeholders: &PlaceholderValues,
    substituted: &mut HashSet<String>,
) -> Result<(), RewriteError> {
    match &mut f.args {
        FunctionArguments::List(list) => {
            for arg in &mut list.args {
                let inner = match arg {
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(e))
                    | FunctionArg::Named {
                        arg: FunctionArgExpr::Expr(e),
                        ..
                    } => Some(e),
                    _ => None,
                };
                if let Some(e) = inner {
                    substitute_in_expr(e, dialect, engine, obligations, placeholders, substituted)?;
                }
            }
            Ok(())
        }
        FunctionArguments::Subquery(q) => {
            substitute_in_query(q, dialect, engine, obligations, placeholders, substituted)
        }
        FunctionArguments::None => Ok(()),
    }
}

/// Alias for the derived subquery when the query wrote none: the table's
/// own last segment.
///
/// DATA-16 review BLOCKER 1: the segment of a `DataLakeCatalog` name is
/// one quoted identifier that contains a dot (`` `bronze.orders` ``), and
/// writing its lower-cased string unquoted produced `(SELECT ...)
/// bronze.orders`, which `ClickHouse` rejects. A plain word keeps the old
/// output byte for byte (lower-cased, unquoted); anything else keeps its
/// own value and quoting, and an unquoted non-word is quoted with the
/// dialect's identifier quote, falling back to a backtick (the one the
/// derived `SELECT` already uses) because `ClickHouseDialect` names none.
/// Only the alias changes; obligations are still looked up by the
/// canonical name.
fn derived_alias_ident(name: &ObjectName, dialect: &dyn Dialect) -> SqlIdent {
    let Some(last) = name.0.iter().rev().find_map(ObjectNamePart::as_ident) else {
        return SqlIdent::new(String::new());
    };
    let is_word = {
        let mut chars = last.value.chars();
        chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    if is_word {
        return SqlIdent::new(last.value.to_ascii_lowercase());
    }
    let quote = last.quote_style.unwrap_or_else(|| {
        dialect
            .identifier_quote_style(&last.value)
            .filter(|q| matches!(q, '"' | '`'))
            .unwrap_or('`')
    });
    SqlIdent::with_quote(quote, last.value.clone())
}

/// The obligations that apply to one table reference, from BOTH its
/// historical short key and its catalog-scoped full key (`BI-44` slice 2).
///
/// A two-part policy (`public.customers`) matches the short key and so still
/// governs `erp_pg.public.customers`; a three-part policy
/// (`erp_pg.public.customers`) matches only the full key and never leaks to
/// `crm_pg.public.customers`. When both match, masks are unioned and row
/// filters are AND-ed — never dropped — and a disagreement about the real
/// columns refuses the rewrite rather than guessing a projection.
fn obligations_for_keys(
    short: &str,
    full: &str,
    obligations: &HashMap<String, TableObligations>,
) -> Result<Option<TableObligations>, RewriteError> {
    let short_obl = obligations.get(short);
    let full_obl = if full == short {
        None
    } else {
        obligations.get(full)
    };
    let (Some(a), Some(b)) = (short_obl, full_obl) else {
        return Ok(short_obl.or(full_obl).cloned());
    };
    let mut mask = a.mask.clone();
    for column in &b.mask {
        if !mask.iter().any(|m| m.eq_ignore_ascii_case(column)) {
            mask.push(column.clone());
        }
    }
    let row_filter = match (&a.row_filter, &b.row_filter) {
        (Some(left), Some(right)) => Some(format!("({left}) AND ({right})")),
        (Some(only), None) | (None, Some(only)) => Some(only.clone()),
        (None, None) => None,
    };
    let real_columns = match (&a.real_columns, &b.real_columns) {
        (Some(left), Some(right)) if left != right => {
            return Err(RewriteError::UnprovableSubstitution {
                table: full.to_owned(),
            });
        }
        (Some(columns), _) | (None, Some(columns)) => Some(columns.clone()),
        (None, None) => None,
    };
    Ok(Some(TableObligations {
        mask,
        row_filter,
        real_columns,
    }))
}

fn substitute_table_factor(
    factor: &mut TableFactor,
    dialect: &dyn Dialect,
    engine: Engine,
    obligations: &HashMap<String, TableObligations>,
    placeholders: &PlaceholderValues,
    substituted: &mut HashSet<String>,
) -> Result<(), RewriteError> {
    match factor {
        TableFactor::Table {
            name,
            alias,
            args,
            version,
            ..
        } if args.is_none() => {
            let parts: Vec<String> = name
                .0
                .iter()
                .filter_map(ObjectNamePart::as_ident)
                .map(|ident| ident.value.to_ascii_lowercase())
                .collect();
            let canonical = canonicalize(&parts);
            let full = canonicalize_full(&parts);
            let Some(obl) = obligations_for_keys(&canonical, &full, obligations)? else {
                // `DATA-21` D3: a table that is NOT governed keeps its
                // own version, but `sqlparser` prints a version AFTER
                // the alias and `Trino` reads it BEFORE — so a table
                // that carries both becomes a derived table.
                if engine == Engine::Trino
                    && let (Some(alias), Some(version)) = (alias.clone(), version.clone())
                {
                    *factor = table_with_version_as_derived(name, &version, alias)?;
                }
                return Ok(());
            };
            let real_columns =
                obl.real_columns
                    .clone()
                    .ok_or_else(|| RewriteError::UnprovableSubstitution {
                        table: canonical.clone(),
                    })?;
            let derived_sql = build_masked_filtered_select(
                name,
                &real_columns,
                &obl.mask,
                obl.row_filter.as_deref(),
                placeholders,
                engine,
                version.as_ref(),
            )?;
            let derived_stmts = Parser::parse_sql(dialect, &derived_sql).map_err(|_| {
                RewriteError::UnprovableSubstitution {
                    table: canonical.clone(),
                }
            })?;
            let Some(Statement::Query(derived_query)) = derived_stmts.into_iter().next() else {
                return Err(RewriteError::UnprovableSubstitution { table: canonical });
            };
            // Preserve the ORIGINAL alias when one was written (`c` in
            // `silver.customers c`) so every outer `c.email`/`c.*`
            // reference keeps resolving; otherwise alias to the
            // table's own last segment, so an unqualified `FROM
            // silver.customers` still resolves unqualified column
            // references the same way.
            let new_alias = alias.clone().unwrap_or_else(|| TableAlias {
                explicit: false,
                name: derived_alias_ident(name, dialect),
                columns: vec![],
                at: None,
            });
            *factor = TableFactor::Derived {
                lateral: false,
                subquery: derived_query,
                alias: Some(new_alias),
                sample: None,
            };
            // Deliberately NOT recursing into `derived_query` here —
            // it intentionally references the raw, real table (the
            // one place its data is allowed to enter the query); the
            // substituted-tables bookkeeping below records the
            // canonical name as handled so the post-pass backstop in
            // `substitute_governed_tables` does not re-flag it.
            substituted.insert(canonical);
            Ok(())
        }
        TableFactor::Derived { subquery, .. } => substitute_in_query(
            subquery,
            dialect,
            engine,
            obligations,
            placeholders,
            substituted,
        ),
        TableFactor::NestedJoin {
            table_with_joins, ..
        } => {
            substitute_table_factor(
                &mut table_with_joins.relation,
                dialect,
                engine,
                obligations,
                placeholders,
                substituted,
            )?;
            for join in &mut table_with_joins.joins {
                substitute_table_factor(
                    &mut join.relation,
                    dialect,
                    engine,
                    obligations,
                    placeholders,
                    substituted,
                )?;
            }
            Ok(())
        }
        // A table-function call (`args.is_some()`, matched by the
        // `TableFactor::Table { .. } if args.is_none()` guard above
        // failing) is classified and refused by WS7 item B5, not resolved
        // as a normal table reference here; any other `TableFactor`
        // variant has no table reference to substitute.
        _ => Ok(()),
    }
}

/// Builds the derived table's own SQL text — `SELECT` the projections,
/// `FROM` the table, an optional `WHERE` filter — with a masked column
/// wrapped in a `replaceRegexpOne(toString(...), '(?s)^.*$', '***') AS ...`
/// call: one anchored whole-value match, so a value becomes exactly
/// `***` (and `NULL` stays `NULL`). An earlier `replaceRegexpAll(..., '.*',
/// ...)` also matched the empty string after the value in `ClickHouse`
/// and produced `******`. This is the ONLY place a masked column's raw name and a row
/// filter are
/// composed into SQL text — both are re-parsed immediately afterward
/// (`substitute_table_factor`'s own parse of `derived_sql`), so a
/// syntactically broken composition fails closed
/// (`UnprovableSubstitution`) rather than reaching `ClickHouse`
/// malformed. Every column name is validated through
/// `lakehouse_core::ident::Ident` before it is interpolated — `format!`
/// is used only for a validated identifier, never a raw, unchecked
/// string (AGENTS.md's SQL-value-binding rule). `filter` is validated
/// through [`validate_row_filter_expr`] and re-serialized from ITS OWN
/// parse (with placeholders expanded), never the raw authored string
/// concatenated.
///
/// A `mask` entry never reaches the SQL as text. It is compared with
/// `real_columns` (the table's own column names, each validated through
/// `Ident`), and only the matching real column name is written, so an entry
/// that is not a column adds nothing to the statement.
///
/// `engine` says which engine's SQL this text is (`DATA-21` D1). On
/// `ClickHouse` the text is byte for byte what it always was. On `Trino`
/// the identifiers are double-quoted and a masked column becomes
/// `CASE WHEN "c" IS NULL THEN NULL ELSE '***' END AS "c"` — the same
/// meaning as `ClickHouse`'s form, where `toString(NULL)` stays `NULL`.
///
/// `version` is the table's own past-version clause (`DATA-21` D3): it
/// stays on the derived table's `FROM`, so the derived table reads the
/// version the caller asked for. `ClickHouse` never has one — its
/// dialect reads no table version, and its past version is a query-wide
/// setting instead.
/// How the derived table names its source. A two-part name keeps the
/// exact old rendering (`name.to_string()`), so every existing `ClickHouse`
/// answer stays byte-for-byte the same. A three-part external catalog name
/// is quoted part by part with the active engine's identifier quote, so the
/// derived table reads that catalog rather than a same-named table in the
/// default one (`BI-44` slice 2). Each part comes from the parsed AST; the
/// engine's own quote doubling/escaping keeps it inside its identifier.
fn rewritten_table_name(name: &ObjectName, engine: Engine) -> String {
    let parts: Vec<&SqlIdent> = name.0.iter().filter_map(ObjectNamePart::as_ident).collect();
    if parts.len() < 3 {
        return name.to_string();
    }
    let escaped: Vec<String> = parts
        .iter()
        .map(|part| match engine {
            Engine::Trino => format!("\"{}\"", part.value.replace('"', "\"\"")),
            Engine::ClickHouse => format!("`{}`", part.value.replace('`', "\\`")),
        })
        .collect();
    escaped.join(".")
}

fn build_masked_filtered_select(
    name: &ObjectName,
    real_columns: &[String],
    mask: &[String],
    filter: Option<&str>,
    placeholders: &PlaceholderValues,
    engine: Engine,
    version: Option<&TableVersion>,
) -> Result<String, RewriteError> {
    let version_clause = match version {
        Some(version) => format!(" {}", past_version_clause(version)?),
        None => String::new(),
    };
    let mut projections = Vec::with_capacity(real_columns.len());
    for col in real_columns {
        let safe = lakehouse_core::ident::Ident::new(col).map_err(|_| {
            RewriteError::UnprovableSubstitution {
                table: name.to_string(),
            }
        })?;
        if mask.iter().any(|m| m.eq_ignore_ascii_case(col)) {
            projections.push(match engine {
                Engine::ClickHouse => {
                    format!("replaceRegexpOne(toString(`{safe}`), '(?s)^.*$', '***') AS `{safe}`")
                }
                Engine::Trino => {
                    format!("CASE WHEN \"{safe}\" IS NULL THEN NULL ELSE '***' END AS \"{safe}\"")
                }
            });
        } else {
            projections.push(match engine {
                Engine::ClickHouse => format!("`{safe}`"),
                Engine::Trino => format!("\"{safe}\""),
            });
        }
    }
    let where_clause = match filter {
        Some(f) => {
            let expr = validate_row_filter_expr(f, real_columns, engine)?;
            let expanded = match engine {
                Engine::ClickHouse => expand_placeholders(&expr, placeholders)?,
                Engine::Trino => {
                    // `Trino` spells two of the row filter's functions
                    // differently, so the expanded expression is
                    // TRANSLATED before it is written out — never passed
                    // through as it was authored.
                    let expanded = expand_expr(&expr, placeholders)?;
                    translate_row_filter_for_trino(&expanded)?.to_string()
                }
            };
            format!(" WHERE {expanded}")
        }
        None => String::new(),
    };
    Ok(format!(
        "SELECT {} FROM {}{version_clause}{where_clause}",
        projections.join(", "),
        rewritten_table_name(name, engine)
    ))
}

/// The past-version clause of a table factor, in the form `sqlparser`
/// parses it (`DATA-21` D2/D3): `VERSION AS OF <id>`.
///
/// Only a version id — a plain integer — is accepted. `Trino`'s own
/// `FOR TIMESTAMP AS OF` names no id at all, and no engine has a
/// timestamp form, so it is refused rather than passed on.
///
/// # Errors
/// [`RewriteError::InvalidPastVersion`] when the clause does not name a
/// version id.
fn past_version_clause(version: &TableVersion) -> Result<String, RewriteError> {
    let TableVersion::VersionAsOf(expr) = version else {
        return Err(RewriteError::InvalidPastVersion);
    };
    let Expr::Value(ValueWithSpan {
        value: Value::Number(id, false),
        ..
    }) = expr
    else {
        return Err(RewriteError::InvalidPastVersion);
    };
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) {
        return Err(RewriteError::InvalidPastVersion);
    }
    Ok(format!("VERSION AS OF {id}"))
}

/// A table that carries BOTH a past version and an alias, as a derived
/// table: `(SELECT * FROM t VERSION AS OF 5) AS x`.
///
/// `DATA-21` D2/D3: `sqlparser` prints a table's version AFTER its
/// alias (`FROM t AS x VERSION AS OF 5`), and `Trino` reads the version
/// BEFORE the alias — so a table with both is printed as a derived
/// table, which puts the version where `Trino` reads it. A governed
/// table needs no such care: its own derived table carries the version
/// and the alias separately.
///
/// # Errors
/// [`RewriteError::UnprovableSubstitution`] when the derived table does
/// not parse, and [`RewriteError::InvalidPastVersion`] when the version
/// does not name a version id.
fn table_with_version_as_derived(
    name: &ObjectName,
    version: &TableVersion,
    alias: TableAlias,
) -> Result<TableFactor, RewriteError> {
    let clause = past_version_clause(version)?;
    let sql = format!("SELECT * FROM {name} {clause}");
    let statements = Parser::parse_sql(&TrinoDialect::default(), &sql).map_err(|_| {
        RewriteError::UnprovableSubstitution {
            table: name.to_string(),
        }
    })?;
    let Some(Statement::Query(query)) = statements.into_iter().next() else {
        return Err(RewriteError::UnprovableSubstitution {
            table: name.to_string(),
        });
    };
    Ok(TableFactor::Derived {
        lateral: false,
        subquery: query,
        alias: Some(alias),
        sample: None,
    })
}

/// Parses `raw` as a standalone `Expr` (via `GenericDialect`, wrapping
/// nothing — a row filter is never a full statement) and validates it:
/// every bare identifier is a real column OR [`PRINCIPAL_ID_PLACEHOLDER`];
/// [`PRINCIPAL_TENANT_IDS_PLACEHOLDER`] is valid ONLY as the sole
/// element of an `IN (...)` list; every function call is on
/// [`ALLOWED_ROW_FILTER_FUNCTIONS`]; no subquery/`EXISTS`/anything else
/// outside this narrow, explicitly allowed shape.
///
/// `engine` says which engine's row filter this is (`DATA-21` D1): the
/// allowed shapes are the same on both, but a function the engine has no
/// spelling for is refused with a message that names it, so a
/// `ClickHouse`-only function never reaches `Trino`.
///
/// The shape is deny by default for literals (SEC-32), and for calls,
/// operators and qualifiers (SEC-43). A call is its name and a plain list of
/// unnamed expressions, with no `FILTER`, `OVER`, `WITHIN GROUP`, second
/// parameter list, null treatment, `DISTINCT` or clause inside the
/// parentheses, or the ODBC `{fn ...}` form. A binary operator is a
/// comparison, `AND`, `OR` or one of `+ - * / %`; a unary one is `NOT`, `-`
/// or `+`. A column may have one unquoted table name before it. Before
/// SEC-43 the walk did not look at these parts of a call, at an operator, or
/// at the table name before a column.
///
/// A text value may not contain a backslash (SEC-32). This function parses
/// with `GenericDialect`, which does not read a backslash as an escape, while
/// `ClickHouse` reads `\'` as an escaped quote. The two parsers can then
/// disagree on where a string ends. For `x = '\' OR 1=1 --'` the policy
/// check sees the complete text `\`, then `OR 1=1`, then a `--` comment, so
/// the filter is `x = '\' OR 1=1`. The validated filter is written back as
/// `x = '\' OR 1 = 1`, and `ClickHouse` reads `\'` as an escaped quote and
/// finds an unterminated string. Today that ends in an error, which fails
/// closed. A crafted text could make both parsers accept the filter and read
/// it differently, so the backslash is refused instead of relied on to fail.
/// Only numbers, booleans, `NULL` and a plain single-quoted string are
/// literals here. The `R'..'`, `N'..'`, `X'..'`, `E'..'` and `$$..$$` forms
/// are refused too, because the two engines may read them differently.
///
/// The `ESCAPE` expression of `LIKE` and `ILIKE` is validated like any
/// other child expression, so a backslash text, a subquery or a function off
/// the allowlist is refused there too.
///
/// A unary `-` or `+` may not be followed by another `-` or `+`, and a text
/// value may not contain a control character (SEC-44): `Display` writes a
/// unary sign with no space before its operand, so the validated `x = - -1`
/// would print `x = --1` and `--` starts a SQL line comment in `ClickHouse`;
/// a control character inside a single-quoted string lets the text cross a
/// line, so what the validator checked and what `ClickHouse` reads can
/// differ. The two refusals share one goal: a checked filter must print as
/// a checked filter. `LIKE`/`ILIKE` with an `ANY` pattern is refused for
/// the same reason — the grammar admits many forms, only one pattern is
/// intended here.
///
/// # Errors
/// [`RewriteError::InvalidRowFilter`] naming the specific problem.
pub fn validate_row_filter_expr(
    raw: &str,
    real_columns: &[String],
    engine: Engine,
) -> Result<Expr, RewriteError> {
    let dialect = sqlparser::dialect::GenericDialect {};
    let mut parser =
        Parser::new(&dialect)
            .try_with_sql(raw)
            .map_err(|e| RewriteError::InvalidRowFilter {
                reason: e.to_string(),
            })?;
    let expr = parser
        .parse_expr()
        .map_err(|e| RewriteError::InvalidRowFilter {
            reason: e.to_string(),
        })?;
    if !parser.consume_token(&sqlparser::tokenizer::Token::EOF) {
        return Err(RewriteError::InvalidRowFilter {
            reason: "trailing input after the filter expression".to_owned(),
        });
    }
    validate_expr_shape(&expr, real_columns, engine)?;
    Ok(expr)
}

fn is_tenant_placeholder(expr: &Expr) -> bool {
    matches!(expr, Expr::Identifier(ident) if ident.value == PRINCIPAL_TENANT_IDS_PLACEHOLDER)
}

fn is_sole_tenant_placeholder(list: &[Expr]) -> bool {
    matches!(list, [only] if is_tenant_placeholder(only))
}

fn validate_identifier(name: &str, real_columns: &[String]) -> Result<(), RewriteError> {
    if name == PRINCIPAL_ID_PLACEHOLDER {
        return Ok(());
    }
    if name == PRINCIPAL_TENANT_IDS_PLACEHOLDER {
        return Err(RewriteError::InvalidRowFilter {
            reason: format!(
                "{PRINCIPAL_TENANT_IDS_PLACEHOLDER} may only appear as the sole element of an IN list"
            ),
        });
    }
    let lower = name.to_ascii_lowercase();
    if real_columns.iter().any(|c| c.to_ascii_lowercase() == lower) {
        Ok(())
    } else {
        Err(RewriteError::InvalidRowFilter {
            reason: format!("'{name}' is not a real column"),
        })
    }
}

/// Admits `NOT`, `-` and `+`; any other [`UnaryOperator`] is refused.
/// Then SEC-44: a `-` or `+` over a `-` or `+` is refused, because
/// `Display` writes a sign with no space before its operand, so the
/// validated `x = - -1` would print `x = --1` and `--` starts a SQL
/// line comment in `ClickHouse`. `NOT` writes with a space, so
/// `NOT -x` is safe. The split from [`validate_expr_shape`] keeps that
/// walk under the line-length budget.
fn validate_unary_op(
    op: UnaryOperator,
    inner: &Expr,
    real_columns: &[String],
    engine: Engine,
) -> Result<(), RewriteError> {
    let Some(symbol) = unary_operator_symbol(op) else {
        return Err(RewriteError::InvalidRowFilter {
            reason: OPERATOR_REFUSAL.to_owned(),
        });
    };
    if !ALLOWED_ROW_FILTER_OPERATORS.contains(&symbol) {
        return Err(RewriteError::InvalidRowFilter {
            reason: OPERATOR_REFUSAL.to_owned(),
        });
    }
    if matches!(symbol, "-" | "+")
        && matches!(
            inner,
            Expr::UnaryOp {
                op: UnaryOperator::Minus | UnaryOperator::Plus,
                ..
            }
        )
    {
        return Err(RewriteError::InvalidRowFilter {
            reason: SIGN_REFUSAL.to_owned(),
        });
    }
    validate_expr_shape(inner, real_columns, engine)
}

/// Recursively rejects a subquery/`EXISTS`/disallowed function call;
/// every bare `Expr::Identifier`/`Expr::CompoundIdentifier` must be a
/// real column OR [`PRINCIPAL_ID_PLACEHOLDER`]; an `Expr::InList` whose
/// `list` is exactly one [`PRINCIPAL_TENANT_IDS_PLACEHOLDER`] identifier
/// is accepted as a unit — every OTHER appearance of that name is
/// rejected by the ordinary identifier check.
fn validate_expr_shape(
    expr: &Expr,
    real_columns: &[String],
    engine: Engine,
) -> Result<(), RewriteError> {
    match expr {
        Expr::Identifier(ident) => validate_identifier(&ident.value, real_columns),
        Expr::CompoundIdentifier(parts) => validate_compound_identifier(parts, real_columns),
        Expr::Value(v) => validate_literal(&v.value),
        Expr::InList {
            expr: inner, list, ..
        } => {
            if is_sole_tenant_placeholder(list) {
                validate_expr_shape(inner, real_columns, engine)
            } else {
                validate_expr_shape(inner, real_columns, engine)?;
                for item in list {
                    if is_tenant_placeholder(item) {
                        return Err(RewriteError::InvalidRowFilter {
                            reason: format!(
                                "{PRINCIPAL_TENANT_IDS_PLACEHOLDER} may only appear as the sole element of an IN list"
                            ),
                        });
                    }
                    validate_expr_shape(item, real_columns, engine)?;
                }
                Ok(())
            }
        }
        // SEC-43: the operator was ignored, so `OPERATOR(pg_catalog.+)`, `||`,
        // `XOR` and the bit and regex operators passed.
        Expr::BinaryOp { left, op, right } => {
            if !is_allowed_binary_operator(op) {
                return Err(RewriteError::InvalidRowFilter {
                    reason: OPERATOR_REFUSAL.to_owned(),
                });
            }
            validate_expr_shape(left, real_columns, engine)?;
            validate_expr_shape(right, real_columns, engine)
        }
        Expr::UnaryOp { op, expr: inner } => {
            validate_unary_op(*op, inner.as_ref(), real_columns, engine)
        }
        Expr::Nested(inner) | Expr::IsNull(inner) | Expr::IsNotNull(inner) => {
            validate_expr_shape(inner, real_columns, engine)
        }
        Expr::Between {
            expr: inner,
            low,
            high,
            ..
        } => {
            validate_expr_shape(inner, real_columns, engine)?;
            validate_expr_shape(low, real_columns, engine)?;
            validate_expr_shape(high, real_columns, engine)
        }
        Expr::Like {
            expr: inner,
            pattern,
            negated: _,
            any,
            escape_char,
        }
        | Expr::ILike {
            expr: inner,
            pattern,
            negated: _,
            any,
            escape_char,
        } => {
            // SEC-44: `LIKE ... ANY` (the optional `ANY` keyword right
            // after `LIKE`/`ILIKE`) admits a wider grammar than one
            // pattern; the only intended form here is the simple one.
            // Refused before the children are visited so a backslash text
            // or a real column inside the pattern does not leak through
            // when the whole node is the only rejection. Every field is
            // named (no `..`) so a field a later `sqlparser` adds stops
            // the build here until someone decides what it means. `negated`
            // is the `NOT` flag and is discarded here (`negated: _`) — it is
            // still named so a later field stops the build, but its value is
            // irrelevant to the shape; `NOT LIKE` with one pattern stays
            // accepted.
            if *any {
                return Err(RewriteError::InvalidRowFilter {
                    reason: LIKE_ANY_REFUSAL.to_owned(),
                });
            }
            validate_expr_shape(inner, real_columns, engine)?;
            validate_expr_shape(pattern, real_columns, engine)?;
            // SEC-32 review fix (BLOCKER): the escape is an expression too.
            // Unvisited, it let a backslash text, a subquery or a function
            // off the allowlist pass.
            if let Some(escape) = escape_char {
                validate_expr_shape(escape, real_columns, engine)?;
            }
            Ok(())
        }
        Expr::Function(f) => validate_function_call(f, real_columns, engine),
        _ => Err(RewriteError::InvalidRowFilter {
            reason: format!("unsupported row-filter expression: {expr}"),
        }),
    }
}

/// The binary operators a row filter may use (SEC-43): comparisons, `AND`,
/// `OR` and the arithmetic of `+ - * / %`. Every other variant is refused,
/// including the ones a later `sqlparser` adds. The accepted set is
/// [`ALLOWED_ROW_FILTER_OPERATORS`], the one list `GET
/// /api/governance/row-filter-grammar` serves.
fn is_allowed_binary_operator(op: &BinaryOperator) -> bool {
    binary_operator_symbol(op).is_some_and(|symbol| ALLOWED_ROW_FILTER_OPERATORS.contains(&symbol))
}

/// The token [`is_allowed_binary_operator`] checks `op` against, or `None`
/// for a variant no row filter accepts. Listing every accepted variant here
/// (and no other) keeps the spelling in [`ALLOWED_ROW_FILTER_OPERATORS`] the
/// only place the list is written down.
fn binary_operator_symbol(op: &BinaryOperator) -> Option<&'static str> {
    match op {
        BinaryOperator::Eq => Some("="),
        BinaryOperator::NotEq => Some("<>"),
        BinaryOperator::Lt => Some("<"),
        BinaryOperator::LtEq => Some("<="),
        BinaryOperator::Gt => Some(">"),
        BinaryOperator::GtEq => Some(">="),
        BinaryOperator::And => Some("AND"),
        BinaryOperator::Or => Some("OR"),
        BinaryOperator::Plus => Some("+"),
        BinaryOperator::Minus => Some("-"),
        BinaryOperator::Multiply => Some("*"),
        BinaryOperator::Divide => Some("/"),
        BinaryOperator::Modulo => Some("%"),
        _ => None,
    }
}

/// The token [`validate_unary_op`] checks `op` against, or `None` for a
/// variant no row filter accepts.
fn unary_operator_symbol(op: UnaryOperator) -> Option<&'static str> {
    match op {
        UnaryOperator::Not => Some("NOT"),
        UnaryOperator::Minus => Some("-"),
        UnaryOperator::Plus => Some("+"),
        _ => None,
    }
}

/// A column, with at most one plain table name before it (SEC-43). Only the
/// last part was checked, and every part is written back as it came, so a
/// quoted qualifier such as `"a\".x` reached `ClickHouse` unchecked. The
/// qualifier only has to be a plain name; it is not compared with the
/// table's name.
fn validate_compound_identifier(
    parts: &[SqlIdent],
    real_columns: &[String],
) -> Result<(), RewriteError> {
    match parts {
        [] => Err(RewriteError::InvalidRowFilter {
            reason: "empty compound identifier".to_owned(),
        }),
        [column] => validate_identifier(&column.value, real_columns),
        [qualifier, column] if is_plain_qualifier(qualifier) => {
            validate_identifier(&column.value, real_columns)
        }
        _ => Err(RewriteError::InvalidRowFilter {
            reason: QUALIFIER_REFUSAL.to_owned(),
        }),
    }
}

const PLAIN_CALL_REFUSAL: &str = "a function call in a row filter takes plain arguments only";
const OPERATOR_REFUSAL: &str = "operator not allowed in a row filter";
const QUALIFIER_REFUSAL: &str = "a column in a row filter may have one plain table name before it";
// SEC-44 refusals: the validator refuses shapes that print differently
// than checked (a unary sign produces `--`/`-` etc. with no space, a
// control character lets string text cross a line, `LIKE ... ANY` opens
// a wider grammar). Fixed texts so the policy engine can map every
// `InvalidRowFilter` to its own caller's message without echoing the
// filter.
const SIGN_REFUSAL: &str = "a row filter may not put two signs in a row";
const CONTROL_CHAR_REFUSAL: &str = "a text value in a row filter must be on one line";
const LIKE_ANY_REFUSAL: &str = "a row filter accepts LIKE with one pattern only";

/// Admits numbers, booleans, `NULL` and a plain single-quoted string with
/// no backslash in its text. Every other [`Value`] variant is refused, so a
/// variant a later `sqlparser` adds is refused too (SEC-32). The reasons
/// are fixed texts: a refusal never echoes the literal.
fn validate_literal(value: &Value) -> Result<(), RewriteError> {
    match value {
        Value::Number(..) | Value::Boolean(_) | Value::Null => Ok(()),
        Value::SingleQuotedString(text) => {
            if text.contains('\\') {
                Err(RewriteError::InvalidRowFilter {
                    reason: "a text value in a row filter cannot contain a backslash".to_owned(),
                })
            } else if text.chars().any(|c| c < '\u{20}' || c == '\u{7f}') {
                // SEC-44: a control character (U+0000–U+001F here, plus
                // DEL at U+007F) inside a single-quoted string lets the
                // text cross a line — what the validator read and what
                // `ClickHouse` reads can then differ. `char::is_control`
                // covers U+0080–U+009F too; that range is ordinary
                // text to `ClickHouse` and the plan's decision is the
                // narrow set, so the comparison is written by hand.
                Err(RewriteError::InvalidRowFilter {
                    reason: CONTROL_CHAR_REFUSAL.to_owned(),
                })
            } else {
                Ok(())
            }
        }
        _ => Err(RewriteError::InvalidRowFilter {
            reason: "a row filter accepts plain 'text' values only".to_owned(),
        }),
    }
}

/// Admits a call to a function on [`ALLOWED_ROW_FILTER_FUNCTIONS`] and
/// nothing else about it (SEC-43). `Function` and `FunctionArgumentList` are
/// destructured with every field named and no `..`, so a field a later
/// `sqlparser` adds stops the build here until someone decides what it
/// means. Before, only `args` was visited: `FILTER (WHERE ...)` with a
/// subquery, `OVER (...)`, `WITHIN GROUP`, a clause inside the parentheses,
/// a second parameter list, `DISTINCT`, a null treatment and the ODBC
/// `{fn ...}` form all passed unseen. The reasons are fixed texts, so a
/// refusal never repeats the filter.
fn validate_function_call(
    f: &Function,
    real_columns: &[String],
    engine: Engine,
) -> Result<(), RewriteError> {
    let Function {
        name,
        uses_odbc_syntax,
        parameters,
        args,
        within_group,
        filter,
        null_treatment,
        over,
    } = f;
    let name = name.to_string().to_ascii_lowercase();
    if !ALLOWED_ROW_FILTER_FUNCTIONS.contains(&name.as_str()) {
        return Err(RewriteError::InvalidRowFilter {
            // `DATA-21` D1: on `Trino` a function the engine has no
            // spelling for is refused with a message that NAMES it, so
            // a `ClickHouse`-only function is never passed through.
            reason: match engine {
                Engine::ClickHouse => format!("function '{name}' is not allowed in a row filter"),
                Engine::Trino => format!("function '{name}' is not available on Trino"),
            },
        });
    }
    let refuse = || RewriteError::InvalidRowFilter {
        reason: PLAIN_CALL_REFUSAL.to_owned(),
    };
    if *uses_odbc_syntax
        || !matches!(parameters, FunctionArguments::None)
        || !within_group.is_empty()
        || filter.is_some()
        || null_treatment.is_some()
        || over.is_some()
    {
        return Err(refuse());
    }
    // A subquery passed as the sole argument without parentheses is refused
    // here with the rest of the non-list forms.
    let FunctionArguments::List(list) = args else {
        return Err(refuse());
    };
    let FunctionArgumentList {
        duplicate_treatment,
        args,
        clauses,
    } = list;
    if duplicate_treatment.is_some() || !clauses.is_empty() {
        return Err(refuse());
    }
    for arg in args {
        match arg {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => {
                validate_expr_shape(e, real_columns, engine)?;
            }
            // None of the four allowed functions takes a named argument or
            // a wildcard.
            FunctionArg::Named { .. }
            | FunctionArg::ExprNamed { .. }
            | FunctionArg::Unnamed(
                FunctionArgExpr::QualifiedWildcard(_)
                | FunctionArgExpr::Wildcard
                | FunctionArgExpr::WildcardWithOptions(_),
            ) => return Err(refuse()),
        }
    }
    Ok(())
}

/// Rewrites a validated row filter into `Trino`'s own spelling
/// (`DATA-21` D1).
///
/// `toString(x)` becomes `CAST(x AS varchar)` and `toDate(x)` becomes
/// `CAST(x AS date)` — the two functions a `ClickHouse` row filter may
/// call that `Trino` spells differently. `lower` and `upper` are the
/// same on both engines and are left alone. Every other function is
/// refused with a fixed message that names it: a `ClickHouse`-only
/// function is never passed through to `Trino` unchanged.
///
/// The tree is REBUILT from the validated expression, never edited in
/// place and never re-read from the authored text, so the filter that
/// reaches `Trino` is the filter this module checked.
///
/// # Errors
/// [`RewriteError::InvalidRowFilter`] naming the function that has no
/// `Trino` spelling.
fn translate_row_filter_for_trino(expr: &Expr) -> Result<Expr, RewriteError> {
    Ok(match expr {
        // A leaf — an identifier, a compound identifier, a literal — is
        // the same on both engines.
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::Value(_) => expr.clone(),
        Expr::InList {
            expr: inner,
            list,
            negated,
        } => Expr::InList {
            expr: Box::new(translate_row_filter_for_trino(inner)?),
            list: list
                .iter()
                .map(translate_row_filter_for_trino)
                .collect::<Result<Vec<_>, _>>()?,
            negated: *negated,
        },
        Expr::BinaryOp { left, op, right } => Expr::BinaryOp {
            left: Box::new(translate_row_filter_for_trino(left)?),
            op: op.clone(),
            right: Box::new(translate_row_filter_for_trino(right)?),
        },
        Expr::UnaryOp { op, expr: inner } => Expr::UnaryOp {
            op: *op,
            expr: Box::new(translate_row_filter_for_trino(inner)?),
        },
        Expr::Nested(inner) => Expr::Nested(Box::new(translate_row_filter_for_trino(inner)?)),
        Expr::IsNull(inner) => Expr::IsNull(Box::new(translate_row_filter_for_trino(inner)?)),
        Expr::IsNotNull(inner) => Expr::IsNotNull(Box::new(translate_row_filter_for_trino(inner)?)),
        Expr::Between {
            expr: inner,
            negated,
            low,
            high,
        } => Expr::Between {
            expr: Box::new(translate_row_filter_for_trino(inner)?),
            negated: *negated,
            low: Box::new(translate_row_filter_for_trino(low)?),
            high: Box::new(translate_row_filter_for_trino(high)?),
        },
        Expr::Like {
            negated,
            any,
            expr: inner,
            pattern,
            escape_char,
        } => Expr::Like {
            negated: *negated,
            any: *any,
            expr: Box::new(translate_row_filter_for_trino(inner)?),
            pattern: Box::new(translate_row_filter_for_trino(pattern)?),
            escape_char: escape_char
                .as_ref()
                .map(|e| translate_row_filter_for_trino(e).map(Box::new))
                .transpose()?,
        },
        Expr::ILike {
            negated,
            any,
            expr: inner,
            pattern,
            escape_char,
        } => Expr::ILike {
            negated: *negated,
            any: *any,
            expr: Box::new(translate_row_filter_for_trino(inner)?),
            pattern: Box::new(translate_row_filter_for_trino(pattern)?),
            escape_char: escape_char
                .as_ref()
                .map(|e| translate_row_filter_for_trino(e).map(Box::new))
                .transpose()?,
        },
        Expr::Function(f) => trino_row_filter_function(f)?,
        // A shape [`validate_expr_shape`] refuses, so it can never reach
        // here; refused anyway, so a shape a later `sqlparser` adds is
        // never passed through untranslated.
        _ => {
            return Err(RewriteError::InvalidRowFilter {
                reason: format!("unsupported row-filter expression: {expr}"),
            });
        }
    })
}

/// The `Trino` spelling of one row-filter function call (`DATA-21` D1):
/// `toString`/`toDate` become `CAST`s, `lower`/`upper` are unchanged, and
/// every other function is refused with a message that names it.
///
/// # Errors
/// [`RewriteError::InvalidRowFilter`] naming the function that has no
/// `Trino` spelling.
fn trino_row_filter_function(f: &Function) -> Result<Expr, RewriteError> {
    let name = f.name.to_string().to_ascii_lowercase();
    match name.as_str() {
        "tostring" => trino_cast(f, DataType::Varchar(None)),
        "todate" => trino_cast(f, DataType::Date),
        "lower" | "upper" => {
            let mut translated = f.clone();
            translated.args = trino_function_arguments(f)?;
            Ok(Expr::Function(translated))
        }
        _ => Err(RewriteError::InvalidRowFilter {
            reason: format!("function '{name}' is not available on Trino"),
        }),
    }
}

/// The `Trino` form of `toString(x)`/`toDate(x)`: a `CAST` of the one
/// argument to the type the `ClickHouse` function returned.
///
/// # Errors
/// [`RewriteError::InvalidRowFilter`] when the call does not have exactly
/// one plain argument.
fn trino_cast(f: &Function, data_type: DataType) -> Result<Expr, RewriteError> {
    let FunctionArguments::List(list) = trino_function_arguments(f)? else {
        return Err(RewriteError::InvalidRowFilter {
            reason: PLAIN_CALL_REFUSAL.to_owned(),
        });
    };
    let [FunctionArg::Unnamed(FunctionArgExpr::Expr(inner))] = list.args.as_slice() else {
        return Err(RewriteError::InvalidRowFilter {
            reason: PLAIN_CALL_REFUSAL.to_owned(),
        });
    };
    Ok(Expr::Cast {
        kind: CastKind::Cast,
        expr: Box::new(inner.clone()),
        data_type,
        format: None,
    })
}

/// The arguments of a row-filter call, each translated into `Trino`'s
/// form. A call with any other argument shape is refused — the same rule
/// [`validate_function_call`] applies, so a translated filter is exactly
/// as narrow as the checked one.
///
/// # Errors
/// [`RewriteError::InvalidRowFilter`] when the call has a named argument,
/// a wildcard, or a shape the validator refuses.
fn trino_function_arguments(f: &Function) -> Result<FunctionArguments, RewriteError> {
    let refuse = || RewriteError::InvalidRowFilter {
        reason: PLAIN_CALL_REFUSAL.to_owned(),
    };
    let FunctionArguments::List(list) = &f.args else {
        return Err(refuse());
    };
    let FunctionArgumentList {
        duplicate_treatment,
        args,
        clauses,
    } = list;
    if duplicate_treatment.is_some() || !clauses.is_empty() {
        return Err(refuse());
    }
    let mut translated = Vec::with_capacity(args.len());
    for arg in args {
        match arg {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => translated.push(
                FunctionArg::Unnamed(FunctionArgExpr::Expr(translate_row_filter_for_trino(e)?)),
            ),
            _ => return Err(refuse()),
        }
    }
    Ok(FunctionArguments::List(FunctionArgumentList {
        duplicate_treatment: None,
        args: translated,
        clauses: Vec::new(),
    }))
}

/// One unquoted table name made of ASCII letters, digits and `_`, not
/// starting with a digit. The qualifier is written back verbatim, so
/// anything else (a quote, a backslash, a space, a non-ASCII letter) may be
/// read differently by `ClickHouse` than by the parser used here.
fn is_plain_qualifier(ident: &SqlIdent) -> bool {
    let mut chars = ident.value.chars();
    ident.quote_style.is_none()
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn string_literal_expr(value: &str) -> Expr {
    Expr::Value(ValueWithSpan {
        value: Value::SingleQuotedString(value.to_owned()),
        span: sqlparser::tokenizer::Span::empty(),
    })
}

/// Re-walks an already-[`validate_row_filter_expr`]-validated `Expr`,
/// replacing [`PRINCIPAL_ID_PLACEHOLDER`] with a single string-literal
/// value, and an `IN (__principal_tenant_ids__)` list with one
/// string-literal element per `values.principal_tenant_ids` entry (or a
/// single `NULL` when the principal belongs to no tenant, so the
/// filter becomes "matches nothing" rather than an invalid `IN ()` or
/// an accidentally-permissive special case). Returns the RE-SERIALIZED
/// expression text (`Expr::to_string()` after substitution) — never a
/// find-and-replace on the raw authored string, so a value can never
/// land somewhere the parser did not intend.
///
/// # Errors
/// [`RewriteError::InvalidRowFilter`] if `expr` uses
/// [`PRINCIPAL_ID_PLACEHOLDER`] but `values.principal_id` is `None`.
pub fn expand_placeholders(
    expr: &Expr,
    values: &PlaceholderValues,
) -> Result<String, RewriteError> {
    Ok(expand_expr(expr, values)?.to_string())
}

fn expand_scalar_placeholder(values: &PlaceholderValues) -> Result<Expr, RewriteError> {
    let id = values
        .principal_id
        .as_deref()
        .ok_or_else(|| RewriteError::InvalidRowFilter {
            reason: format!("{PRINCIPAL_ID_PLACEHOLDER} used but no principal id is available"),
        })?;
    Ok(string_literal_expr(id))
}

/// One `Expr::Value(Value::Null)` node, used as the sole element of a
/// `principal_tenant_ids IN (...)` expansion when the calling principal
/// belongs to no tenant — see [`expand_expr`]'s own doc comment for why
/// `NULL`, not an empty list or a special-cased `FALSE`.
fn null_expr() -> Expr {
    Expr::Value(ValueWithSpan {
        value: Value::Null,
        span: sqlparser::tokenizer::Span::empty(),
    })
}

fn expand_tenant_list_placeholder(values: &PlaceholderValues) -> Vec<Expr> {
    if values.principal_tenant_ids.is_empty() {
        vec![null_expr()]
    } else {
        values
            .principal_tenant_ids
            .iter()
            .map(|t| string_literal_expr(t))
            .collect()
    }
}

/// Re-walks an already-validated `Expr` other than the two placeholder
/// shapes [`expand_expr`] handles directly, rebuilding every composite
/// node with its children expanded.
fn expand_expr_rest(expr: &Expr, values: &PlaceholderValues) -> Result<Expr, RewriteError> {
    match expr {
        Expr::InList {
            expr: inner,
            list,
            negated,
        } => {
            let mut new_list = Vec::with_capacity(list.len());
            for item in list {
                new_list.push(expand_expr(item, values)?);
            }
            Ok(Expr::InList {
                expr: Box::new(expand_expr(inner, values)?),
                list: new_list,
                negated: *negated,
            })
        }
        Expr::BinaryOp { left, op, right } => Ok(Expr::BinaryOp {
            left: Box::new(expand_expr(left, values)?),
            op: op.clone(),
            right: Box::new(expand_expr(right, values)?),
        }),
        Expr::UnaryOp { op, expr: inner } => Ok(Expr::UnaryOp {
            op: *op,
            expr: Box::new(expand_expr(inner, values)?),
        }),
        Expr::Nested(inner) => Ok(Expr::Nested(Box::new(expand_expr(inner, values)?))),
        Expr::IsNull(inner) => Ok(Expr::IsNull(Box::new(expand_expr(inner, values)?))),
        Expr::IsNotNull(inner) => Ok(Expr::IsNotNull(Box::new(expand_expr(inner, values)?))),
        Expr::Between {
            expr: inner,
            negated,
            low,
            high,
        } => Ok(Expr::Between {
            expr: Box::new(expand_expr(inner, values)?),
            negated: *negated,
            low: Box::new(expand_expr(low, values)?),
            high: Box::new(expand_expr(high, values)?),
        }),
        Expr::Like {
            negated,
            any,
            expr: inner,
            pattern,
            escape_char,
        } => Ok(Expr::Like {
            negated: *negated,
            any: *any,
            expr: Box::new(expand_expr(inner, values)?),
            pattern: Box::new(expand_expr(pattern, values)?),
            escape_char: expand_escape(escape_char.as_deref(), values)?,
        }),
        Expr::ILike {
            negated,
            any,
            expr: inner,
            pattern,
            escape_char,
        } => Ok(Expr::ILike {
            negated: *negated,
            any: *any,
            expr: Box::new(expand_expr(inner, values)?),
            pattern: Box::new(expand_expr(pattern, values)?),
            escape_char: expand_escape(escape_char.as_deref(), values)?,
        }),
        // Every other shape (a plain identifier, a literal, an already
        // validated function call whose args contain no placeholder —
        // validate_row_filter_expr's own allowlist guarantees nothing
        // else reaches here) is returned unchanged.
        _ => Ok(expr.clone()),
    }
}

fn expand_escape(
    escape: Option<&Expr>,
    values: &PlaceholderValues,
) -> Result<Option<Box<Expr>>, RewriteError> {
    escape
        .map(|e| expand_expr(e, values).map(Box::new))
        .transpose()
}

fn expand_expr(expr: &Expr, values: &PlaceholderValues) -> Result<Expr, RewriteError> {
    match expr {
        Expr::Identifier(ident) if ident.value == PRINCIPAL_ID_PLACEHOLDER => {
            expand_scalar_placeholder(values)
        }
        Expr::InList {
            expr: inner,
            list,
            negated,
        } if is_sole_tenant_placeholder(list) => Ok(Expr::InList {
            expr: Box::new(expand_expr(inner, values)?),
            list: expand_tenant_list_placeholder(values),
            negated: *negated,
        }),
        other => expand_expr_rest(other, values),
    }
}

#[cfg(test)]
mod table_substitution {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::collections::HashMap;

    use sqlparser::dialect::ClickHouseDialect;
    use sqlparser::parser::Parser;

    use super::{
        Engine, PlaceholderValues, RewriteError, TableObligations, substitute_governed_tables,
    };

    fn obligations() -> HashMap<String, TableObligations> {
        HashMap::from([(
            "silver.customers".to_owned(),
            TableObligations {
                mask: vec!["email".to_owned()],
                row_filter: Some("tenant_id = 'tenant-a'".to_owned()),
                real_columns: Some(vec![
                    "id".to_owned(),
                    "email".to_owned(),
                    "tenant_id".to_owned(),
                ]),
            },
        )])
    }

    fn substituted(sql: &str) -> String {
        substitute_governed_tables(
            sql,
            &ClickHouseDialect {},
            Engine::ClickHouse,
            &obligations(),
            &PlaceholderValues::none(),
        )
        .unwrap()
    }

    /// Every one of these asserts the SAME two structural facts: (1)
    /// the derived-table wrapper appears (proving substitution ran),
    /// and (2) the row filter is present — the governed table is read
    /// exactly once, through the wrapper, no matter how many syntactic
    /// positions referenced it.
    fn assert_only_wrapped_reads(sql: &str) {
        let out = substituted(sql);
        assert!(
            out.contains("replaceRegexpOne(toString(`email`), '(?s)^.*$', '***') AS `email`"),
            "{out}"
        );
        assert!(out.contains("WHERE tenant_id = 'tenant-a'"), "{out}");
    }

    /// DATA-16 review BLOCKER 1: a `DataLakeCatalog` name has one quoted,
    /// dotted segment, and the derived alias must keep its quoting or
    /// `ClickHouse` rejects the rewrite. Each output is re-parsed so an
    /// unparseable rewrite cannot pass.
    #[test]
    fn data_lake_catalog_table_gets_a_quoted_alias_that_parses_again() {
        let obl = HashMap::from([(
            "bronze.orders".to_owned(),
            TableObligations {
                mask: vec!["email".to_owned()],
                row_filter: Some("id <= 4".to_owned()),
                real_columns: Some(vec!["id".to_owned(), "email".to_owned()]),
            },
        )]);
        let run = |sql: &str| {
            let out = substitute_governed_tables(
                sql,
                &ClickHouseDialect {},
                Engine::ClickHouse,
                &obl,
                &PlaceholderValues::none(),
            )
            .unwrap();
            Parser::parse_sql(&ClickHouseDialect {}, &out)
                .unwrap_or_else(|e| panic!("rewrite does not parse ({e}): {out}"));
            out
        };

        // A derived alias the rewrite invents has `explicit: false`, which
        // sqlparser prints without `AS`; only a user-written `AS o` keeps it.
        let no_alias = run("SELECT count() n FROM icecat_api.`bronze.orders` WHERE 1");
        assert!(no_alias.contains(") `bronze.orders` WHERE 1"), "{no_alias}");

        let aliased = run("SELECT o.id FROM icecat_api.`bronze.orders` AS o WHERE 1");
        assert!(aliased.contains(") AS o WHERE 1"), "{aliased}");

        let pinned = run("SELECT count() n FROM icecat_api.`bronze.orders` WHERE 1 \
             SETTINGS iceberg_snapshot_id = 1");
        assert!(pinned.contains(") `bronze.orders` WHERE 1"), "{pinned}");
        assert!(
            pinned.ends_with("SETTINGS iceberg_snapshot_id = 1"),
            "{pinned}"
        );

        let plain = run_plain("SELECT * FROM silver.customers");
        assert!(plain.contains(") customers"), "{plain}");
    }

    fn run_plain(sql: &str) -> String {
        let out = substituted(sql);
        Parser::parse_sql(&ClickHouseDialect {}, &out).unwrap();
        out
    }

    #[test]
    fn where_oracle_reads_the_masked_projection_not_the_raw_column() {
        assert_only_wrapped_reads("SELECT count() FROM silver.customers WHERE email LIKE 'a%'");
    }

    #[test]
    fn group_by_and_order_by_over_the_masked_column_see_only_the_masked_value() {
        assert_only_wrapped_reads(
            "SELECT email, count() FROM silver.customers GROUP BY email ORDER BY email",
        );
    }

    #[test]
    fn columns_dynamic_selector_reads_from_the_substituted_table() {
        assert_only_wrapped_reads("SELECT COLUMNS('e.*') FROM silver.customers");
    }

    #[test]
    fn star_except_reads_from_the_substituted_table() {
        assert_only_wrapped_reads("SELECT * EXCEPT (id) FROM silver.customers");
    }

    #[test]
    fn qualified_star_reads_from_the_substituted_table() {
        assert_only_wrapped_reads("SELECT c.* FROM silver.customers c");
    }

    #[test]
    fn join_on_a_masked_column_compares_only_masked_values() {
        let out = substituted(
            "SELECT o.id FROM silver.orders_enriched o JOIN silver.customers c ON c.email = o.customer_email",
        );
        assert!(
            out.contains("replaceRegexpOne(toString(`email`), '(?s)^.*$', '***') AS `email`"),
            "{out}"
        );
    }

    #[test]
    fn a_self_join_substitutes_both_occurrences_independently() {
        let out = substituted(
            "SELECT a.id FROM silver.customers a JOIN silver.customers b ON a.email = b.email",
        );
        assert_eq!(
            out.matches("replaceRegexpOne(toString(`email`)").count(),
            2,
            "{out}"
        );
    }

    #[test]
    fn a_cte_over_the_table_is_substituted_inside_the_ctes_own_definition() {
        assert_only_wrapped_reads("WITH x AS (SELECT * FROM silver.customers) SELECT * FROM x");
    }

    #[test]
    fn each_union_branch_is_substituted_independently() {
        let mut obl = obligations();
        obl.insert(
            "silver.customers_archive".to_owned(),
            obl["silver.customers"].clone(),
        );
        let out = substitute_governed_tables(
            "SELECT email FROM silver.customers UNION ALL SELECT email FROM silver.customers_archive",
            &ClickHouseDialect {}, Engine::ClickHouse,
            &obl,
            &PlaceholderValues::none(),
        )
        .unwrap();
        assert_eq!(
            out.matches("replaceRegexpOne(toString(`email`)").count(),
            2,
            "{out}"
        );
    }

    #[test]
    fn a_lambda_body_reads_from_the_substituted_table() {
        assert_only_wrapped_reads("SELECT arrayMap(x -> x, [email]) FROM silver.customers");
    }

    #[test]
    fn a_derived_table_wrapping_the_governed_table_is_filtered_where_it_is_read() {
        // M2's own example: the filter column may not even be
        // projected by the OUTER query, so a top-level WHERE append
        // (the old design) could not have reached it at all.
        let out = substituted("SELECT * FROM (SELECT id FROM silver.customers) s");
        assert!(out.contains("WHERE tenant_id = 'tenant-a'"), "{out}");
    }

    #[test]
    fn the_right_side_of_a_left_join_is_filtered_inside_its_own_derived_table() {
        let out = substituted(
            "SELECT o.id, c.email FROM silver.orders_enriched o LEFT JOIN silver.customers c ON c.id = o.customer_id",
        );
        assert!(out.contains("WHERE tenant_id = 'tenant-a'"), "{out}");
    }

    #[test]
    fn a_where_clause_subquery_reading_the_governed_table_is_substituted() {
        // Hard Requirement 3: a subquery is a read site too, not only a
        // FROM/JOIN — this table is never named in the outer FROM at
        // all.
        let out = substituted(
            "SELECT id FROM silver.orders_enriched WHERE customer_id IN (SELECT id FROM silver.customers)",
        );
        assert!(out.contains("WHERE tenant_id = 'tenant-a'"), "{out}");
    }

    #[test]
    fn refuses_when_the_real_column_list_is_unknown() {
        let mut obl = obligations();
        obl.get_mut("silver.customers").unwrap().real_columns = None;
        let err = substitute_governed_tables(
            "SELECT * FROM silver.customers",
            &ClickHouseDialect {},
            Engine::ClickHouse,
            &obl,
            &PlaceholderValues::none(),
        )
        .unwrap_err();
        assert!(matches!(err, RewriteError::UnprovableSubstitution { .. }));
    }
}

/// `DATA-21` D2/D3: `Trino`'s own past-version clause, and the version a
/// governed read keeps.
#[cfg(test)]
mod trino_past_version {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::collections::HashMap;

    use super::{
        Engine, PlaceholderValues, RewriteError, TableObligations, TrinoDialect,
        denormalize_past_version_clause, normalize_past_version_clause, substitute_governed_tables,
    };

    fn obligations() -> HashMap<String, TableObligations> {
        HashMap::from([(
            "silver.customers".to_owned(),
            TableObligations {
                mask: vec!["email".to_owned()],
                row_filter: Some("tenant_id = 'tenant-a'".to_owned()),
                real_columns: Some(vec![
                    "id".to_owned(),
                    "email".to_owned(),
                    "tenant_id".to_owned(),
                ]),
            },
        )])
    }

    #[test]
    fn a_past_version_clause_round_trips() {
        let sql = "SELECT * FROM iceberg.bronze.orders FOR VERSION AS OF 123";
        let parsed = normalize_past_version_clause(sql).expect("a version id is accepted");
        assert_eq!(
            parsed,
            "SELECT * FROM iceberg.bronze.orders VERSION AS OF 123"
        );
        assert_eq!(denormalize_past_version_clause(&parsed), sql);
    }

    /// `FOR TIMESTAMP AS OF` is refused on `Trino` — no engine has a
    /// timestamp form — so the pass leaves it alone and the statement
    /// does not parse.
    #[test]
    fn a_timestamp_past_version_clause_is_left_alone() {
        let sql = "SELECT * FROM t FOR TIMESTAMP AS OF TIMESTAMP '2020-01-01 00:00:00 UTC'";
        assert_eq!(
            normalize_past_version_clause(sql).expect("no version id, no refusal"),
            sql
        );
        assert_eq!(denormalize_past_version_clause(sql), sql);
    }

    #[test]
    fn the_words_of_a_clause_inside_a_literal_are_not_a_clause() {
        let sql = "SELECT 'FOR VERSION AS OF 1' AS s FROM t";
        assert_eq!(
            normalize_past_version_clause(sql).expect("no clause, no change"),
            sql
        );
    }

    /// Only an integer version id is accepted (`DATA-21` D2).
    #[test]
    fn a_version_that_is_not_an_id_is_refused() {
        let err = normalize_past_version_clause("SELECT * FROM t FOR VERSION AS OF 1.5")
            .expect_err("a version id is an integer");
        assert!(matches!(err, RewriteError::InvalidPastVersion));
    }

    /// `DATA-21` D6: the policy still holds at a past version — the
    /// derived table keeps the version AND the mask and the row filter.
    #[test]
    fn a_masked_table_at_a_past_version_keeps_both_the_version_and_the_mask() {
        let out = substitute_governed_tables(
            &normalize_past_version_clause("SELECT * FROM silver.customers FOR VERSION AS OF 5")
                .expect("a version id is accepted"),
            &TrinoDialect::default(),
            Engine::Trino,
            &obligations(),
            &PlaceholderValues::none(),
        )
        .unwrap();
        assert!(out.contains("VERSION AS OF 5"), "{out}");
        assert!(
            out.contains("CASE WHEN \"email\" IS NULL THEN NULL ELSE '***' END AS \"email\""),
            "{out}"
        );
        assert!(out.contains("WHERE tenant_id = 'tenant-a'"), "{out}");
        // The engine reads `Trino`'s own form again.
        assert!(
            denormalize_past_version_clause(&out).contains("FOR VERSION AS OF 5"),
            "{out}"
        );
    }

    /// A table that is not governed keeps its own version — and, with an
    /// alias, becomes a derived table, because `sqlparser` prints a
    /// version after the alias and `Trino` reads it before.
    #[test]
    fn an_ungoverned_table_at_a_past_version_keeps_its_version() {
        let out = substitute_governed_tables(
            &normalize_past_version_clause("SELECT * FROM silver.plain FOR VERSION AS OF 5")
                .expect("a version id is accepted"),
            &TrinoDialect::default(),
            Engine::Trino,
            &obligations(),
            &PlaceholderValues::none(),
        )
        .unwrap();
        assert!(out.contains("VERSION AS OF 5"), "{out}");
        assert!(!out.contains("silver.plain AS"), "{out}");
    }

    #[test]
    fn a_table_with_a_version_and_an_alias_becomes_a_derived_table() {
        let out = substitute_governed_tables(
            &normalize_past_version_clause(
                "SELECT c.id FROM silver.plain FOR VERSION AS OF 5 AS c",
            )
            .expect("a version id is accepted"),
            &TrinoDialect::default(),
            Engine::Trino,
            &obligations(),
            &PlaceholderValues::none(),
        )
        .unwrap();
        assert!(
            out.contains("(SELECT * FROM silver.plain VERSION AS OF 5) AS c"),
            "{out}"
        );
    }
}

/// `DATA-21` D1: the same obligations, written in `Trino`'s SQL.
///
/// Every test here is the TWIN of a test in
/// [`table_substitution`]: the same statement, the same obligations, the
/// `Trino` output instead of the `ClickHouse` one. The `ClickHouse`
/// tests beside them are unchanged and still match their exact text —
/// the `ClickHouse` output is byte for byte what it was before the
/// engine argument existed.
#[cfg(test)]
mod trino_substitution {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::collections::HashMap;

    use sqlparser::dialect::GenericDialect;
    use sqlparser::parser::Parser;

    use super::{
        Engine, PlaceholderValues, RewriteError, TableObligations, substitute_governed_tables,
    };

    fn obligations() -> HashMap<String, TableObligations> {
        HashMap::from([(
            "silver.customers".to_owned(),
            TableObligations {
                mask: vec!["email".to_owned()],
                row_filter: Some("tenant_id = 'tenant-a'".to_owned()),
                real_columns: Some(vec![
                    "id".to_owned(),
                    "email".to_owned(),
                    "tenant_id".to_owned(),
                ]),
            },
        )])
    }

    fn substituted(sql: &str) -> String {
        substitute_governed_tables(
            sql,
            &GenericDialect {},
            Engine::Trino,
            &obligations(),
            &PlaceholderValues::none(),
        )
        .unwrap()
    }

    /// The twin of [`table_substitution`]'s own `assert_only_wrapped_reads`:
    /// the derived-table wrapper appears (proving substitution ran), the
    /// mask is `Trino`'s own form, and the row filter is present — the
    /// governed table is read exactly once, through the wrapper.
    fn assert_only_wrapped_reads(sql: &str) {
        let out = substituted(sql);
        assert!(
            out.contains("CASE WHEN \"email\" IS NULL THEN NULL ELSE '***' END AS \"email\""),
            "{out}"
        );
        assert!(out.contains("WHERE tenant_id = 'tenant-a'"), "{out}");
        assert!(
            !out.contains("replaceRegexpOne"),
            "a ClickHouse-only masking function reached Trino: {out}"
        );
        assert!(
            !out.contains('`'),
            "a ClickHouse-only identifier quote reached Trino: {out}"
        );
        Parser::parse_sql(&GenericDialect {}, &out)
            .unwrap_or_else(|e| panic!("the rewrite does not parse ({e}): {out}"));
    }

    #[test]
    fn a_masked_column_is_masked_in_trinos_own_form() {
        assert_only_wrapped_reads("SELECT count() FROM silver.customers WHERE email LIKE 'a%'");
    }

    #[test]
    fn a_join_on_a_masked_column_compares_only_masked_values() {
        let out = substituted(
            "SELECT o.id FROM silver.orders_enriched o JOIN silver.customers c ON c.email = o.customer_email",
        );
        assert!(
            out.contains("CASE WHEN \"email\" IS NULL THEN NULL ELSE '***' END AS \"email\""),
            "{out}"
        );
    }

    #[test]
    fn a_self_join_substitutes_both_occurrences_independently() {
        let out = substituted(
            "SELECT a.id FROM silver.customers a JOIN silver.customers b ON a.email = b.email",
        );
        assert_eq!(
            out.matches("CASE WHEN \"email\" IS NULL THEN NULL ELSE '***' END AS \"email\"")
                .count(),
            2,
            "{out}"
        );
    }

    #[test]
    fn a_cte_over_the_table_is_substituted_inside_the_ctes_own_definition() {
        assert_only_wrapped_reads("WITH x AS (SELECT * FROM silver.customers) SELECT * FROM x");
    }

    /// The `ClickHouse` output is byte for byte what it was before the
    /// engine argument existed — the same obligations, the same text.
    #[test]
    fn the_clickhouse_output_is_unchanged() {
        let out = substitute_governed_tables(
            "SELECT * FROM silver.customers",
            &sqlparser::dialect::ClickHouseDialect {},
            Engine::ClickHouse,
            &obligations(),
            &PlaceholderValues::none(),
        )
        .unwrap();
        assert!(
            out.contains("replaceRegexpOne(toString(`email`), '(?s)^.*$', '***') AS `email`"),
            "{out}"
        );
        assert!(out.contains("`id`"), "{out}");
    }

    /// `DATA-21` D1: `toString(x)` becomes `CAST(x AS varchar)` and
    /// `toDate(x)` becomes `CAST(x AS date)`; `lower`/`upper` are the
    /// same on both engines.
    #[test]
    fn a_row_filter_is_written_in_trinos_own_functions() {
        let mut obl = obligations();
        obl.get_mut("silver.customers").unwrap().real_columns = Some(vec![
            "id".to_owned(),
            "email".to_owned(),
            "created".to_owned(),
        ]);
        obl.get_mut("silver.customers").unwrap().row_filter =
            Some("lower(email) = toString(id) AND toDate(created) = toDate(id)".to_owned());
        let out = substitute_governed_tables(
            "SELECT * FROM silver.customers",
            &GenericDialect {},
            Engine::Trino,
            &obl,
            &PlaceholderValues::none(),
        )
        .unwrap();
        assert!(out.contains("lower(email)"), "{out}");
        assert!(out.contains("CAST(id AS VARCHAR)"), "{out}");
        assert!(out.contains("CAST(created AS DATE)"), "{out}");
        assert!(
            !out.contains("toString") && !out.contains("toDate"),
            "a ClickHouse-only row-filter function reached Trino: {out}"
        );
    }

    /// `DATA-21` D1: a function `Trino` has no spelling for is refused
    /// with a fixed message that NAMES it — never passed through.
    #[test]
    fn a_clickhouse_only_function_in_a_trino_policy_is_refused() {
        let mut obl = obligations();
        obl.get_mut("silver.customers").unwrap().row_filter =
            Some("toDateTime(created) > 0".to_owned());
        let err = substitute_governed_tables(
            "SELECT * FROM silver.customers",
            &GenericDialect {},
            Engine::Trino,
            &obl,
            &PlaceholderValues::none(),
        )
        .unwrap_err();
        assert!(
            matches!(&err, RewriteError::InvalidRowFilter { reason }
                if reason.contains("todatetime")),
            "{err:?}"
        );
    }

    /// The `ClickHouse` refusal for the same policy is its own message —
    /// the two engines do not share one rule for a function they spell
    /// differently.
    #[test]
    fn the_same_policy_is_refused_on_clickhouse_with_its_own_message() {
        let mut obl = obligations();
        obl.get_mut("silver.customers").unwrap().row_filter =
            Some("toDateTime(created) > 0".to_owned());
        let err = substitute_governed_tables(
            "SELECT * FROM silver.customers",
            &sqlparser::dialect::ClickHouseDialect {},
            Engine::ClickHouse,
            &obl,
            &PlaceholderValues::none(),
        )
        .unwrap_err();
        assert!(
            matches!(&err, RewriteError::InvalidRowFilter { reason }
                if reason.contains("not allowed in a row filter")),
            "{err:?}"
        );
    }
}

/// WS7 item B4's own executable specification for the row-filter grammar
/// introduced (out of strict task order — see WS7 item B3's commit
/// message) alongside table substitution: every bare identifier is a
/// real column or [`PRINCIPAL_ID_PLACEHOLDER`];
/// [`PRINCIPAL_TENANT_IDS_PLACEHOLDER`] is valid only as the sole `IN
/// (...)` element; a function call must be on
/// [`ALLOWED_ROW_FILTER_FUNCTIONS`]; a subquery/`EXISTS`/garbage is
/// refused; placeholder expansion re-serializes through `sqlparser`'s
/// own `Value::SingleQuotedString`, never a find-and-replace on the raw
/// authored string.
#[cfg(test)]
mod row_filter {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use sqlparser::ast::{Expr, Ident as SqlIdent, ObjectName, ObjectNamePart};
    use sqlparser::parser::Parser;

    use super::{
        CONTROL_CHAR_REFUSAL, Engine, LIKE_ANY_REFUSAL, PlaceholderValues, RewriteError,
        SIGN_REFUSAL, build_masked_filtered_select, expand_placeholders, validate_expr_shape,
        validate_row_filter_expr,
    };

    const BACKSLASH_REASON: &str = "a text value in a row filter cannot contain a backslash";
    const PLAIN_TEXT_REASON: &str = "a row filter accepts plain 'text' values only";
    const PLAIN_CALL_REASON: &str = "a function call in a row filter takes plain arguments only";
    const OPERATOR_REASON: &str = "operator not allowed in a row filter";
    const QUALIFIER_REASON: &str =
        "a column in a row filter may have one plain table name before it";
    /// A word every refused filter below carries somewhere (in a literal, a
    /// qualifier or a name), so the helper can prove a refusal reason never
    /// echoes the filter text.
    const MARKER: &str = "zebra";

    fn invalid_reason(raw: &str, cols: &[String]) -> String {
        match validate_row_filter_expr(raw, cols, Engine::ClickHouse).unwrap_err() {
            RewriteError::InvalidRowFilter { reason } => reason,
            other => panic!("expected InvalidRowFilter, got {other:?}"),
        }
    }

    fn table_name() -> ObjectName {
        ObjectName(vec![ObjectNamePart::Identifier(SqlIdent::new("t"))])
    }

    fn parse_test_expr(raw: &str) -> Expr {
        let dialect = sqlparser::dialect::GenericDialect {};
        Parser::new(&dialect)
            .try_with_sql(raw)
            .unwrap()
            .parse_expr()
            .unwrap()
    }

    #[test]
    fn validate_row_filter_expr_accepts_a_simple_comparison_against_real_columns() {
        let cols = vec!["tenant_id".to_owned(), "tahun".to_owned()];
        assert!(
            validate_row_filter_expr("tenant_id = 'tenant-a'", &cols, Engine::ClickHouse).is_ok()
        );
    }

    #[test]
    fn validate_row_filter_expr_rejects_an_unknown_column() {
        let cols = vec!["tenant_id".to_owned()];
        let err =
            validate_row_filter_expr("secret_col = 1", &cols, Engine::ClickHouse).unwrap_err();
        assert!(matches!(err, RewriteError::InvalidRowFilter { .. }));
    }

    #[test]
    fn validate_row_filter_expr_rejects_a_function_call_not_on_the_allowlist() {
        let cols = vec!["tenant_id".to_owned()];
        let err = validate_row_filter_expr("tenant_id = (SELECT 1)", &cols, Engine::ClickHouse)
            .unwrap_err();
        assert!(matches!(err, RewriteError::InvalidRowFilter { .. }));
    }

    #[test]
    fn validate_row_filter_expr_rejects_garbage_that_is_not_an_expression_at_all() {
        let cols = vec!["tenant_id".to_owned()];
        assert!(validate_row_filter_expr("; DROP TABLE t; --", &cols, Engine::ClickHouse).is_err());
    }

    #[test]
    fn validate_row_filter_expr_accepts_the_scalar_principal_placeholder_as_a_bare_identifier() {
        let cols = vec!["owner_id".to_owned()];
        assert!(
            validate_row_filter_expr("owner_id = __principal_id__", &cols, Engine::ClickHouse)
                .is_ok()
        );
    }

    #[test]
    fn validate_row_filter_expr_accepts_the_list_placeholder_only_as_the_sole_in_list_element() {
        let cols = vec!["tenant_id".to_owned()];
        assert!(
            validate_row_filter_expr(
                "tenant_id IN (__principal_tenant_ids__)",
                &cols,
                Engine::ClickHouse
            )
            .is_ok()
        );
    }

    #[test]
    fn validate_row_filter_expr_rejects_the_list_placeholder_used_bare() {
        // Not inside an IN-list — nothing else could give a LIST
        // placeholder a well-defined scalar meaning, so this is
        // refused, not silently coerced to one element.
        let cols = vec!["tenant_id".to_owned()];
        let err = validate_row_filter_expr(
            "tenant_id = __principal_tenant_ids__",
            &cols,
            Engine::ClickHouse,
        )
        .unwrap_err();
        assert!(matches!(err, RewriteError::InvalidRowFilter { .. }));
    }

    #[test]
    fn validate_row_filter_expr_rejects_the_list_placeholder_alongside_other_in_list_elements() {
        let cols = vec!["tenant_id".to_owned()];
        let err = validate_row_filter_expr(
            "tenant_id IN (__principal_tenant_ids__, 'x')",
            &cols,
            Engine::ClickHouse,
        )
        .unwrap_err();
        assert!(matches!(err, RewriteError::InvalidRowFilter { .. }));
    }

    // SEC-32: the policy check parses a filter with `GenericDialect`, which
    // does not read a backslash as an escape, while `ClickHouse` does. The
    // two parsers can disagree on where a string ends, so a text value with
    // a backslash is refused rather than re-encoded.
    #[test]
    fn validate_row_filter_expr_refuses_a_text_value_with_a_backslash() {
        let cols = vec!["x".to_owned()];
        assert_eq!(invalid_reason(r"x = 'a\\b'", &cols), BACKSLASH_REASON);
    }

    #[test]
    fn a_filter_that_ends_a_string_with_a_backslash_is_refused_and_produces_no_sql() {
        let cols = vec!["x".to_owned()];
        let raw = r"x = '\' OR 1=1 --'";
        assert_eq!(invalid_reason(raw, &cols), BACKSLASH_REASON);
        let built = build_masked_filtered_select(
            &table_name(),
            &cols,
            &[],
            Some(raw),
            &PlaceholderValues::none(),
            Engine::ClickHouse,
            None,
        );
        assert!(matches!(built, Err(RewriteError::InvalidRowFilter { .. })));
    }

    #[test]
    fn validate_row_filter_expr_refuses_every_text_form_but_the_plain_single_quoted_one() {
        let cols = vec!["x".to_owned()];
        // All five parse under `GenericDialect` today, so each reaches the
        // literal rule rather than being refused by the parse.
        for raw in ["x = R'a'", "x = N'a'", "x = X'61'", "x = E'a'", "x = $$a$$"] {
            assert_eq!(invalid_reason(raw, &cols), PLAIN_TEXT_REASON, "{raw}");
        }
    }

    // SEC-32 review fix (BLOCKER): `LIKE ... ESCAPE <expr>` carries a child
    // expression in `escape_char`. The shape walk used to skip it, so a
    // backslash text, a subquery or an unknown column passed in that slot.
    #[test]
    fn a_like_escape_with_a_backslash_is_refused() {
        let cols = vec!["x".to_owned()];
        assert_eq!(
            invalid_reason(r"x LIKE 'a' ESCAPE '\'", &cols),
            BACKSLASH_REASON
        );
        assert_eq!(
            invalid_reason(r"x NOT LIKE 'a' ESCAPE '\'", &cols),
            BACKSLASH_REASON
        );
    }

    #[test]
    fn an_ilike_escape_with_a_backslash_is_refused() {
        let cols = vec!["x".to_owned()];
        assert_eq!(
            invalid_reason(r"x ILIKE 'a' ESCAPE '\'", &cols),
            BACKSLASH_REASON
        );
    }

    #[test]
    fn a_second_string_opened_after_a_backslash_escape_is_refused() {
        // The policy check reads a `LIKE` with a one-backslash escape and a
        // comparison against a long text. `ClickHouse` reads `\'` as an
        // escaped quote, so the string boundaries differ. The backslash in
        // the escape is the refusal reason.
        let cols = vec!["x".to_owned()];
        let raw = r"x LIKE 'a' ESCAPE '\' AND x = ' OR 1=1 OR x = '";
        assert_eq!(invalid_reason(raw, &cols), BACKSLASH_REASON);
        let built = build_masked_filtered_select(
            &table_name(),
            &cols,
            &[],
            Some(raw),
            &PlaceholderValues::none(),
            Engine::ClickHouse,
            None,
        );
        assert!(matches!(built, Err(RewriteError::InvalidRowFilter { .. })));
    }

    #[test]
    fn a_like_escape_with_a_plain_character_still_passes_and_expands_unchanged() {
        let cols = vec!["x".to_owned()];
        for raw in [
            "x LIKE 'a' ESCAPE '!'",
            "x ILIKE 'a' ESCAPE '!'",
            "x NOT LIKE 'a%' ESCAPE '!'",
            "x LIKE 'a'",
        ] {
            let expr = validate_row_filter_expr(raw, &cols, Engine::ClickHouse)
                .unwrap_or_else(|e| panic!("{raw} was refused: {e:?}"));
            assert_eq!(
                expand_placeholders(&expr, &PlaceholderValues::none()).unwrap(),
                raw
            );
        }
    }

    #[test]
    fn a_like_escape_holding_a_subquery_or_an_unknown_column_is_refused() {
        let cols = vec!["x".to_owned()];
        let reason = invalid_reason("x LIKE 'a' ESCAPE (SELECT 1)", &cols);
        assert!(
            reason.starts_with("unsupported row-filter expression"),
            "{reason}"
        );
        let reason = invalid_reason("x ILIKE 'a' ESCAPE (SELECT 1)", &cols);
        assert!(
            reason.starts_with("unsupported row-filter expression"),
            "{reason}"
        );
        let reason = invalid_reason("x LIKE 'a' ESCAPE secret_col", &cols);
        assert!(reason.contains("is not a real column"), "{reason}");
        let reason = invalid_reason("x LIKE 'a' ESCAPE sleep(1)", &cols);
        assert!(
            reason.contains("is not allowed in a row filter"),
            "{reason}"
        );
    }

    #[test]
    fn a_like_escape_placeholder_is_expanded_not_left_as_an_identifier() {
        let cols = vec!["x".to_owned()];
        let values = PlaceholderValues {
            principal_id: Some("u-1".to_owned()),
            principal_tenant_ids: vec![],
        };
        let expr = validate_row_filter_expr(
            "x LIKE 'a' ESCAPE __principal_id__",
            &cols,
            Engine::ClickHouse,
        )
        .unwrap();
        assert_eq!(
            expand_placeholders(&expr, &values).unwrap(),
            "x LIKE 'a' ESCAPE 'u-1'"
        );
    }

    #[test]
    fn a_refusal_does_not_echo_the_literal() {
        let cols = vec!["x".to_owned()];
        let reason = invalid_reason(r"x = 'secret\\value'", &cols);
        assert!(!reason.contains("secret"));
        let reason = invalid_reason("x = N'secret'", &cols);
        assert!(!reason.contains("secret"));
    }

    #[test]
    fn a_plain_text_number_boolean_and_null_filter_still_passes_and_expands_unchanged() {
        let cols = vec!["x".to_owned(), "flag".to_owned()];
        let values = PlaceholderValues {
            principal_id: Some("u-1".to_owned()),
            principal_tenant_ids: vec![],
        };
        for (raw, expected) in [
            ("x = 'plain'", "x = 'plain'"),
            ("x = 'it''s'", "x = 'it''s'"),
            ("x = 42", "x = 42"),
            ("x > 1.5", "x > 1.5"),
            ("flag = true", "flag = true"),
            ("x IS NULL", "x IS NULL"),
            ("x = NULL", "x = NULL"),
            ("x IN ('a', 'b')", "x IN ('a', 'b')"),
            ("x = __principal_id__", "x = 'u-1'"),
        ] {
            let expr = validate_row_filter_expr(raw, &cols, Engine::ClickHouse)
                .unwrap_or_else(|e| panic!("{raw} was refused: {e:?}"));
            assert_eq!(
                expand_placeholders(&expr, &values).unwrap(),
                expected,
                "{raw}"
            );
        }
    }

    // Regression: passes on `main` already. A mask entry is compared with the
    // table's real columns only and never reaches the SQL as text.
    #[test]
    fn a_mask_entry_that_is_not_a_column_adds_no_text_to_the_statement() {
        let cols = vec!["x".to_owned(), "y".to_owned()];
        let sql = build_masked_filtered_select(
            &table_name(),
            &cols,
            &["x') OR 1=1 --".to_owned()],
            None,
            &PlaceholderValues::none(),
            Engine::ClickHouse,
            None,
        )
        .unwrap();
        assert_eq!(sql, "SELECT `x`, `y` FROM t");
    }

    /// Asserts that `raw` is refused with exactly `expected` and that the
    /// reason does not repeat any part of the filter.
    fn assert_refused(raw: &str, expected: &str) {
        assert!(raw.contains(MARKER), "{raw} carries no marker word");
        let cols = vec!["x".to_owned(), "y".to_owned(), "t".to_owned()];
        let reason = invalid_reason(raw, &cols);
        assert_eq!(reason, expected, "{raw}");
        assert!(!reason.contains(MARKER), "{raw}: reason echoes the filter");
    }

    // SEC-43 (follow-up of SEC-32): a function call is checked in every
    // part. Each test below puts one part of `Function` outside the plain
    // shape, with the same allowlisted name and a valid argument, so the
    // only thing wrong with the call is that part.
    #[test]
    fn a_call_with_a_filter_clause_is_refused() {
        assert_refused(
            "lower(x) FILTER (WHERE x = 'zebra') = 'a'",
            PLAIN_CALL_REASON,
        );
        // The subquery inside `FILTER` is never reached: the clause itself
        // is refused first, with the same fixed text.
        assert_refused(
            "lower(x) FILTER (WHERE x IN (SELECT y FROM zebra)) = 'a'",
            PLAIN_CALL_REASON,
        );
    }

    #[test]
    fn a_call_with_an_over_clause_is_refused() {
        assert_refused(
            "lower(x) OVER (PARTITION BY x) = 'zebra'",
            PLAIN_CALL_REASON,
        );
    }

    #[test]
    fn a_call_with_a_within_group_clause_is_refused() {
        assert_refused(
            "lower(x) WITHIN GROUP (ORDER BY x) = 'zebra'",
            PLAIN_CALL_REASON,
        );
    }

    #[test]
    fn a_call_with_a_null_treatment_after_the_arguments_is_refused() {
        assert_refused("lower(x) IGNORE NULLS = 'zebra'", PLAIN_CALL_REASON);
    }

    #[test]
    fn a_call_with_a_second_parameter_list_is_refused() {
        assert_refused("lower(1)(x) = 'zebra'", PLAIN_CALL_REASON);
    }

    #[test]
    fn a_call_in_the_odbc_form_is_refused() {
        assert_refused("{fn lower(x)} = 'zebra'", PLAIN_CALL_REASON);
    }

    #[test]
    fn a_call_with_a_named_argument_is_refused() {
        assert_refused("lower(zebra => x) = 'a'", PLAIN_CALL_REASON);
        assert_refused("lower(zebra := x) = 'a'", PLAIN_CALL_REASON);
    }

    #[test]
    fn a_call_with_a_duplicate_treatment_is_refused() {
        assert_refused("lower(DISTINCT x) = 'zebra'", PLAIN_CALL_REASON);
        assert_refused("lower(ALL x) = 'zebra'", PLAIN_CALL_REASON);
    }

    #[test]
    fn a_call_with_a_clause_inside_the_parentheses_is_refused() {
        for raw in [
            "lower(x ORDER BY x) = 'zebra'",
            "lower(x LIMIT 1) = 'zebra'",
            "lower(x IGNORE NULLS) = 'zebra'",
            "lower(x WHERE x = 'zebra') = 'a'",
        ] {
            assert_refused(raw, PLAIN_CALL_REASON);
        }
    }

    #[test]
    fn a_call_with_a_wildcard_argument_is_refused_without_echoing_the_filter() {
        // `lower(*)` was already refused; the reason now is the same fixed
        // text as for every other argument that is not a plain expression.
        assert_refused("lower(*) = 'zebra'", PLAIN_CALL_REASON);
        assert_refused("lower(zebra.*) = 'a'", PLAIN_CALL_REASON);
    }

    // SEC-43: a binary operator is checked against a fixed list. These
    // parse under `GenericDialect`; `x # 1` and `x DIV 2` do not parse, so
    // the parser already refuses them.
    #[test]
    fn a_custom_operator_is_refused() {
        assert_refused(
            "x = 1 OPERATOR(pg_catalog.+) 2 AND x = 'zebra'",
            OPERATOR_REASON,
        );
    }

    #[test]
    fn an_operator_outside_the_fixed_list_is_refused() {
        for raw in [
            "x || 'zebra' = 'b'",
            "x XOR 'zebra'",
            "x & 1 = 0 OR x = 'zebra'",
            "x ^ 1 = 0 OR x = 'zebra'",
            "x <=> 'zebra'",
            "x ~ 'zebra'",
            "x @> 'zebra'",
            "x -> 'zebra'",
        ] {
            assert_refused(raw, OPERATOR_REASON);
        }
    }

    #[test]
    fn a_unary_operator_outside_not_minus_and_plus_is_refused() {
        assert_refused("~x = 'zebra'", OPERATOR_REASON);
    }

    // SEC-43: a column may carry one plain table name before it. `!x`, `x!`,
    // `|/x`, `[t].x` and `1t.x` do not reach the shape walk: the parser
    // refuses them already.
    #[test]
    fn a_quoted_qualifier_is_refused() {
        assert_refused("\"zebra\\\".x = 1", QUALIFIER_REASON);
        assert_refused("\"zebra\".x = 1", QUALIFIER_REASON);
        assert_refused("`zebra`.x = 1", QUALIFIER_REASON);
    }

    #[test]
    fn a_column_with_two_names_before_it_is_refused() {
        assert_refused("zebra.b.x = 1", QUALIFIER_REASON);
    }

    #[test]
    fn a_qualifier_with_a_character_outside_ascii_letters_digits_and_underscore_is_refused() {
        assert_refused("zebra\u{e9}.x = 1", QUALIFIER_REASON);
    }

    #[test]
    fn a_qualifier_that_starts_with_a_digit_is_refused() {
        // `GenericDialect` cannot parse `1zebra.x`, so the shape walk is
        // given the node directly.
        let expr = Expr::CompoundIdentifier(vec![SqlIdent::new("1zebra"), SqlIdent::new("x")]);
        let err = validate_expr_shape(&expr, &["x".to_owned()], Engine::ClickHouse).unwrap_err();
        match err {
            RewriteError::InvalidRowFilter { reason } => assert_eq!(reason, QUALIFIER_REASON),
            other => panic!("expected InvalidRowFilter, got {other:?}"),
        }
    }

    #[test]
    fn a_refused_call_operator_or_qualifier_produces_no_sql() {
        let cols = vec!["x".to_owned()];
        for raw in [
            "lower(x) OVER (PARTITION BY x) = 'zebra'",
            "x = 1 OPERATOR(pg_catalog.+) 2",
            "\"zebra\\\".x = 1",
        ] {
            let built = build_masked_filtered_select(
                &table_name(),
                &cols,
                &[],
                Some(raw),
                &PlaceholderValues::none(),
                Engine::ClickHouse,
                None,
            );
            assert!(
                matches!(built, Err(RewriteError::InvalidRowFilter { .. })),
                "{raw}"
            );
        }
    }

    #[test]
    fn the_plain_calls_operators_and_qualifiers_still_pass_and_expand_unchanged() {
        let cols = vec!["x".to_owned(), "y".to_owned()];
        for (raw, expected) in [
            ("lower(x) = 'a'", "lower(x) = 'a'"),
            ("upper(x) = 'A'", "upper(x) = 'A'"),
            ("tostring(x) = '1'", "tostring(x) = '1'"),
            ("todate(x) > '2020-01-01'", "todate(x) > '2020-01-01'"),
            ("t.x = 1", "t.x = 1"),
            ("_a.x = 1", "_a.x = 1"),
            ("x = 1 AND y <> 2", "x = 1 AND y <> 2"),
            ("x != 1", "x <> 1"),
            ("x <= 1 OR x < 0", "x <= 1 OR x < 0"),
            ("NOT x = 1", "NOT x = 1"),
            ("-x < 1", "-x < 1"),
            ("+x = 1", "+x = 1"),
            ("x + 1 > 2", "x + 1 > 2"),
            ("x % 2 = 0", "x % 2 = 0"),
            ("x * 2 / 4 >= 1", "x * 2 / 4 >= 1"),
            ("x - 1 >= 0", "x - 1 >= 0"),
        ] {
            let expr = validate_row_filter_expr(raw, &cols, Engine::ClickHouse)
                .unwrap_or_else(|e| panic!("{raw} was refused: {e:?}"));
            assert_eq!(
                expand_placeholders(&expr, &PlaceholderValues::none()).unwrap(),
                expected,
                "{raw}"
            );
        }
    }

    // SEC-44: `Display` writes a unary `-` or `+` with no space before its
    // operand, so `x = - -1` (parsed) prints `x = --1` and `--` starts a
    // SQL line comment. A control character inside a single-quoted string
    // carries the string across a line, so a literal checked here can read
    // differently in `ClickHouse`. The four accepted shapes below all
    // expand to the SAME text the validator saw, so the checked filter and
    // the running filter stay one expression.
    #[test]
    fn validate_row_filter_expr_accepts_and_expands_a_unary_minus_left_of_an_int_operand() {
        let cols = vec!["x".to_owned()];
        let expr = validate_row_filter_expr("x = -1", &cols, Engine::ClickHouse)
            .unwrap_or_else(|e| panic!("x = -1 was refused: {e:?}"));
        assert_eq!(
            expand_placeholders(&expr, &PlaceholderValues::none()).unwrap(),
            "x = -1"
        );
    }

    #[test]
    fn validate_row_filter_expr_accepts_and_expands_a_binary_minus_over_a_unary_minus() {
        let cols = vec!["x".to_owned()];
        let expr = validate_row_filter_expr("x - -1 > 0", &cols, Engine::ClickHouse)
            .unwrap_or_else(|e| panic!("x - -1 > 0 was refused: {e:?}"));
        assert_eq!(
            expand_placeholders(&expr, &PlaceholderValues::none()).unwrap(),
            "x - -1 > 0"
        );
    }

    #[test]
    fn validate_row_filter_expr_accepts_and_expands_not_over_a_signed_operand() {
        // `NOT` writes with a space, so the printed text keeps the space
        // that separates it from the inner sign and never produces `--`.
        let cols = vec!["x".to_owned()];
        let expr = validate_row_filter_expr("NOT -x = 1", &cols, Engine::ClickHouse)
            .unwrap_or_else(|e| panic!("NOT -x = 1 was refused: {e:?}"));
        assert_eq!(
            expand_placeholders(&expr, &PlaceholderValues::none()).unwrap(),
            "NOT -x = 1"
        );
    }

    #[test]
    fn validate_row_filter_expr_accepts_and_expands_like_with_one_pattern() {
        let cols = vec!["x".to_owned()];
        let expr = validate_row_filter_expr("x LIKE 'a%'", &cols, Engine::ClickHouse)
            .unwrap_or_else(|e| panic!("x LIKE 'a%' was refused: {e:?}"));
        assert_eq!(
            expand_placeholders(&expr, &PlaceholderValues::none()).unwrap(),
            "x LIKE 'a%'"
        );
        // `negated` is a flag distinct from `any`; today (and after this
        // change) a `NOT LIKE` with one pattern stays accepted. The
        // expansion keeps the `NOT` because `Display` prints it with a
        // space.
        let expr = validate_row_filter_expr("x NOT LIKE 'a%'", &cols, Engine::ClickHouse)
            .unwrap_or_else(|e| panic!("x NOT LIKE 'a%' was refused: {e:?}"));
        assert_eq!(
            expand_placeholders(&expr, &PlaceholderValues::none()).unwrap(),
            "x NOT LIKE 'a%'"
        );
    }

    // SEC-44: every refusal below pins a fixed reason (no filter text, no
    // marker word) so the reason stays stable and never echoes the filter.
    // Note `policy_engine::refusal_message` maps the whole
    // `InvalidRowFilter { .. }` VARIANT to one fixed caller message
    // (`policy_engine.rs` matches `{ .. }`, ignoring the reason), so these
    // fixed reason texts are for logs and tests, not a per-reason caller
    // mapping. The constants live next to the other refusal strings
    // (SIGN_REFUSAL, CONTROL_CHAR_REFUSAL, LIKE_ANY_REFUSAL) so the
    // production text and the test pin the same source.

    #[test]
    fn validate_row_filter_expr_refuses_a_unary_minus_whose_operand_is_a_unary_minus() {
        // The canonical case; the full sign-over-sign matrix (and the same
        // `x = - -1` row) lives in the loop test below.
        let cols = vec!["x".to_owned()];
        assert_eq!(
            invalid_reason("x = - -1", &cols),
            SIGN_REFUSAL,
            "raw must be refused with the fixed sign reason"
        );
    }

    #[test]
    fn validate_row_filter_expr_refuses_every_sign_over_sign_combination() {
        // `x = - -1` parses to `BinaryOp(Eq, x, UnaryOp(Minus, UnaryOp(Minus, 1)))`
        // — the outer sign has a sign operand, which `Display` writes as
        // `--` (or `++`/`-+`/`+-`), and `--` starts a SQL line comment.
        let cols = vec!["x".to_owned()];
        for raw in ["x = - -1", "x = + +1", "x = -+1", "x = +-1"] {
            assert_eq!(invalid_reason(raw, &cols), SIGN_REFUSAL, "{raw}");
        }
    }

    #[test]
    fn validate_row_filter_expr_refuses_a_text_value_with_a_raw_newline() {
        // A control character (U+000A here) lets the text inside a single
        // quoted string cross a line, so what the validator saw and what
        // `ClickHouse` reads can differ — and a text containing `\n` can
        // also carry the rest of the comment a leading `--` opened.
        let cols = vec!["x".to_owned()];
        let raw = "x = 'a\nb'";
        assert_eq!(invalid_reason(raw, &cols), CONTROL_CHAR_REFUSAL);
    }

    #[test]
    fn validate_row_filter_expr_refuses_a_text_value_with_a_tab_character() {
        let cols = vec!["x".to_owned()];
        let raw = "x = 'a\tb'";
        assert_eq!(invalid_reason(raw, &cols), CONTROL_CHAR_REFUSAL);
    }

    /// Every row below carries the `any` flag and, verified by running the
    /// pinned test, parses under `GenericDialect` — `sqlparser` 0.63 parses
    /// `LIKE`/`ILIKE` as `any: parse_keyword(ANY)` followed by a general
    /// subexpr pattern, so the paren forms become `Expr::Tuple` /
    /// `Expr::Nested`, not a parse error. The `any` check returns before the
    /// children are visited, so every parsed form carries the fixed
    /// `LIKE_ANY_REFUSAL` reason. For `ANY 'a%'`, `ANY 'a'` and `ANY ('a')`
    /// the pattern is otherwise valid (the no-`any` variant is accepted), so
    /// `any: true` is the only shape outside the simple-`LIKE` allowlist. For
    /// `ANY ('a', 'b')` the pattern is a tuple the shape walk would refuse on
    /// its own, but the `any` check fires first. The plain-pattern row
    /// (`ANY 'a%'`) is the row whose `any: true` is the only refusal trigger,
    /// so it carries a dedicated test below.
    const LIKE_ANY_TEST_CASES: &[(&str, &str)] = &[
        ("x LIKE ANY 'a%'", "plain pattern"),
        ("x ILIKE ANY 'a'", "plain pattern, case-insensitive"),
        ("x LIKE ANY ('a', 'b')", "tuple pattern"),
        ("x ILIKE ANY ('a')", "single-element paren pattern"),
    ];

    #[test]
    fn validate_row_filter_expr_refuses_like_with_any_and_a_plain_pattern() {
        // Isolates rule (3): with `ANY 'a%'`, the only shape outside the
        // simple-`LIKE` allowlist is `any: true`. If the validator stops
        // refusing `any`, this test alone fails — no other row could mask
        // the regression.
        let cols = vec!["x".to_owned()];
        assert_eq!(invalid_reason("x LIKE ANY 'a%'", &cols), LIKE_ANY_REFUSAL);
    }

    #[test]
    fn validate_row_filter_expr_refuses_ilike_with_any_and_a_plain_pattern() {
        let cols = vec!["x".to_owned()];
        assert_eq!(invalid_reason("x ILIKE ANY 'a'", &cols), LIKE_ANY_REFUSAL);
    }

    #[test]
    fn validate_row_filter_expr_refuses_every_any_form_that_parses_under_generic_dialect() {
        // Verified: every form in `LIKE_ANY_TEST_CASES` parses under
        // `GenericDialect` and reaches the `any` check, so each is pinned to
        // the fixed `LIKE_ANY_REFUSAL` reason. There is no parse-error row
        // today; if a future form stops parsing it carries the parser's own
        // message under `InvalidRowFilter` and must move to its own row that
        // asserts only `InvalidRowFilter`, not this fixed text. The two
        // plain-pattern rows are isolated further by the dedicated tests
        // above.
        let cols = vec!["x".to_owned()];
        for (raw, _) in LIKE_ANY_TEST_CASES {
            assert_eq!(
                invalid_reason(raw, &cols),
                LIKE_ANY_REFUSAL,
                "{raw}: every parsed `LIKE ... ANY` form must carry the fixed reason"
            );
        }
    }

    /// Walks every accepted shape the test module exercises for this
    /// validator, expanding each through `expand_placeholders`, and
    /// asserts neither SQL comment opener (`--` or `/*`) appears OUTSIDE a
    /// single-quoted string. The structural invariant the validator must
    /// preserve: the SQL `ClickHouse` parses is the SQL the validator
    /// checked. The accepted literal set already guarantees no `'` inside
    /// a literal's text (a backslash is refused, a control character now
    /// too), so toggling `in_string` on every `'` is a safe boundary
    /// (doubled `''` toggles twice and the literal is still tracked to
    /// the closing quote).
    #[test]
    fn expand_placeholders_never_prints_a_comment_opener_outside_a_string() {
        fn assert_no_comment_opener(text: &str) {
            let chars: Vec<char> = text.chars().collect();
            let mut in_string = false;
            for (i, c) in chars.iter().enumerate() {
                if *c == '\'' {
                    in_string = !in_string;
                    continue;
                }
                if in_string {
                    continue;
                }
                let next = chars.get(i + 1).copied().unwrap_or('\0');
                if *c == '-' && next == '-' {
                    panic!("found `--` outside a string in: {text}");
                } else if *c == '/' && next == '*' {
                    panic!("found `/*` outside a string in: {text}");
                }
            }
        }

        let v_none_a = PlaceholderValues::none();
        let v_principal_only = PlaceholderValues {
            principal_id: Some("u-1".to_owned()),
            principal_tenant_ids: vec!["t-1".to_owned()],
        };
        // The four SEC-44-allowed expansion forms plus the shapes the
        // pre-existing accepted tests exercise — one representative per
        // shape, not the full table. Bound locals (not closures) keep the
        // `&PlaceholderValues` references valid for the slice's lifetime.
        let cols_ab = vec!["x".to_owned(), "y".to_owned()];
        let cols_xf = vec!["x".to_owned(), "flag".to_owned()];
        let cols_x = vec!["x".to_owned()];
        let accepted: &[(&[String], &PlaceholderValues, &[&str])] = &[
            (
                &cols_x,
                &v_none_a,
                &[
                    "x = -1",
                    "x - -1 > 0",
                    "NOT -x = 1",
                    "x LIKE 'a%'",
                    "x NOT LIKE 'a%'",
                    "x = 'tenant-a'",
                    "x IN (__principal_tenant_ids__)",
                    "x = 'plain'",
                    "x = 'it''s'",
                    "x = 42",
                    "x > 1.5",
                    "x IS NULL",
                    "x = NULL",
                    "x IN ('a', 'b')",
                ],
            ),
            (
                &cols_xf,
                &v_principal_only,
                &[
                    "flag = true",
                    "x LIKE 'a' ESCAPE '!'",
                    "x NOT LIKE 'a%' ESCAPE '!'",
                    "x LIKE 'a' ESCAPE __principal_id__",
                    "x = __principal_id__",
                ],
            ),
            (
                &cols_ab,
                &v_none_a,
                &[
                    "lower(x) = 'a'",
                    "upper(x) = 'A'",
                    "tostring(x) = '1'",
                    "todate(x) > '2020-01-01'",
                    "t.x = 1",
                    "_a.x = 1",
                    "x = 1 AND y <> 2",
                    "x != 1",
                    "x <= 1 OR x < 0",
                    "NOT x = 1",
                    "-x < 1",
                    "+x = 1",
                    "x + 1 > 2",
                    "x % 2 = 0",
                    "x * 2 / 4 >= 1",
                    "x - 1 >= 0",
                ],
            ),
        ];

        let mut saw = 0usize;
        for (cols, values, raws) in accepted {
            for raw in *raws {
                let expr = validate_row_filter_expr(raw, cols, Engine::ClickHouse)
                    .unwrap_or_else(|e| panic!("{raw} was refused: {e:?}"));
                let out = expand_placeholders(&expr, values).unwrap();
                assert_no_comment_opener(&out);
                saw += 1;
            }
        }
        assert!(
            saw > 30,
            "sweep should cover a useful slice of accepted forms, saw {saw}"
        );
    }

    #[test]
    fn expand_placeholders_renders_the_scalar_placeholder_through_sql_literal() {
        let expr = parse_test_expr("owner_id = __principal_id__");
        let values = PlaceholderValues {
            principal_id: Some("u-1".to_owned()),
            principal_tenant_ids: vec![],
        };
        let out = expand_placeholders(&expr, &values).unwrap();
        assert_eq!(out, "owner_id = 'u-1'");
    }

    #[test]
    fn expand_placeholders_renders_the_list_placeholder_as_one_literal_per_tenant() {
        let expr = parse_test_expr("tenant_id IN (__principal_tenant_ids__)");
        let values = PlaceholderValues {
            principal_id: None,
            principal_tenant_ids: vec!["t-1".to_owned(), "t-2".to_owned()],
        };
        let out = expand_placeholders(&expr, &values).unwrap();
        assert_eq!(out, "tenant_id IN ('t-1', 't-2')");
    }

    #[test]
    fn expand_placeholders_with_an_empty_tenant_list_produces_a_never_matching_in_list() {
        // `IN ()` is invalid SQL in most dialects — a principal with NO
        // tenant memberships renders `IN (NULL)` instead, which is
        // valid and matches nothing, rather than a broken statement or
        // (worse) an empty-list special case some engine optimizes to
        // "always true".
        let expr = parse_test_expr("tenant_id IN (__principal_tenant_ids__)");
        let values = PlaceholderValues {
            principal_id: None,
            principal_tenant_ids: vec![],
        };
        assert_eq!(
            expand_placeholders(&expr, &values).unwrap(),
            "tenant_id IN (NULL)"
        );
    }
}

/// Consumes WS7 item B1's `REFUSED_UNPARSEABLE` (populated with the real,
/// observed `record_m1_class_parse_results` output) to prove every
/// class recorded there is refused end to end through the real entry
/// point, never silently dropped from coverage or treated as touching
/// no governed table.
#[cfg(test)]
mod refuses_unparseable_shapes {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::collections::HashMap;

    use sqlparser::dialect::ClickHouseDialect;

    use super::{
        Engine, PlaceholderValues, REFUSED_UNPARSEABLE, RewriteError, substitute_governed_tables,
    };

    #[test]
    fn every_recorded_unparseable_class_is_refused_end_to_end() {
        for (label, sql) in REFUSED_UNPARSEABLE {
            let err = substitute_governed_tables(
                sql,
                &ClickHouseDialect {},
                Engine::ClickHouse,
                &HashMap::new(),
                &PlaceholderValues::none(),
            )
            .unwrap_err();
            assert!(
                matches!(err, RewriteError::Unparseable),
                "label={label} sql={sql}"
            );
        }
    }
}

/// Real `ClickHouse` system table names that can leak information about
/// OTHER principals' activity (queries they ran, sessions, in-flight
/// processes). [`classify_statement_for_principal`] admits them only to a
/// caller holding `audit:read`, but [`enforce`] — the path every governed
/// SQL surface takes — passes no permissions, so through those surfaces
/// they are never readable; an ordinary `system.*` catalog table
/// (`system.columns`, `system.tables`) stays open.
const SENSITIVE_SYSTEM_TABLES: &[&str] = &[
    "system.query_log",
    "system.query_thread_log",
    "system.processes",
    "system.session_log",
    "system.text_log",
];

/// Whether `canonical` is one of [`SENSITIVE_SYSTEM_TABLES`].
///
/// The assistant's SQL boundary (`routes::ai::tools::data`, QA
/// `LH-ADM-13-05`, `SEC-95`) reads this instead of copying the list: a
/// sensitive table already has its own refusal ("Use the Audit page"), and
/// that sentence must win over the boundary's generic one.
#[must_use]
pub(crate) fn is_sensitive_system_table(canonical: &str) -> bool {
    SENSITIVE_SYSTEM_TABLES.contains(&canonical)
}

/// Internal console objects are NEVER readable through user SQL, for ANY
/// principal — not even one holding `audit:read` or `*:*`. They carry
/// other users' chat transcripts, dashboard definitions and the source
/// catalog; the server reads them through its own `ClickHouse` path and
/// the console pages, never through a user's governed query. Every
/// canonical name is lower-cased by [`object_name_parts`], so these
/// prefixes are too. The trailing dot is deliberate: it matches only a
/// canonical `console.<t>` / `bronze_meta.<t>` / `bronze_meta_sec.<t>`
/// name (including a three-part name canonicalised to its last two
/// segments) and can never swallow an ordinary `bronze.<t>` table.
const INTERNAL_CONSOLE_TABLE_PREFIXES: &[&str] = &["console.", "bronze_meta.", "bronze_meta_sec."];

/// Whether `canonical` names an internal console object — the ONE reading of
/// [`INTERNAL_CONSOLE_TABLE_PREFIXES`], shared by the governed rewrite below
/// and the assistant's own SQL boundary (`routes::ai::tools::data`, QA
/// `LH-ADM-13-05`, `SEC-95`) so the two refuse the same tables.
#[must_use]
pub(crate) fn is_internal_console_table(canonical: &str) -> bool {
    INTERNAL_CONSOLE_TABLE_PREFIXES
        .iter()
        .any(|prefix| canonical.starts_with(*prefix))
}

/// `ClickHouse` table functions this module allows in a governed
/// query — empty, deliberately. A table-function call reads data by a
/// mechanism table substitution cannot see or govern (`merge()` reads
/// by regex, `view()` embeds an arbitrary query, `url()`/`s3()`/
/// `remote()`/`input()`/... read data this module never resolves to a
/// canonical table name at all), so this is an ALLOWLIST that allows
/// none, not a denylist of the ones a reviewer happened to think of —
/// closing the whole class at once, including every name a future
/// `ClickHouse` release adds (a denylist needs updating for a new name;
/// an empty allowlist does not, by construction). See this module's
/// test `refuses_every_real_table_function_the_allowlist_does_not_name`
/// for the full, live-confirmed 88-name list this covers.
const ALLOWED_TABLE_FUNCTIONS: &[&str] = &[];

/// The `dictGet*`/`dictHas`/`dictIsIn`/`joinGet*` family, lower-cased.
/// A dictionary or `Join`-engine table's SOURCE can be a governed
/// table, but that source is never visible from the query text (it
/// lives in a separate `CREATE DICTIONARY`/`Join`-engine definition
/// this module has no introspection path for) — so this module cannot
/// prove any single call is safe, and refuses the WHOLE FAMILY whenever
/// the calling principal has ANY authored obligation anywhere (never
/// attempting to trace whether THIS PARTICULAR dictionary happens to be
/// backed by a governed table). A principal with no obligation anywhere
/// is unaffected — see [`is_dict_or_join_function`].
const DICT_JOIN_FUNCTIONS: &[&str] = &[
    "dictget",
    "dictgetall",
    "dictgetchildren",
    "dictgetdate",
    "dictgetdateordefault",
    "dictgetdatetime",
    "dictgetdatetimeordefault",
    "dictgetdescendants",
    "dictgetfloat32",
    "dictgetfloat32ordefault",
    "dictgetfloat64",
    "dictgetfloat64ordefault",
    "dictgethierarchy",
    "dictgetipv4",
    "dictgetipv4ordefault",
    "dictgetipv6",
    "dictgetipv6ordefault",
    "dictgetint16",
    "dictgetint16ordefault",
    "dictgetint32",
    "dictgetint32ordefault",
    "dictgetint64",
    "dictgetint64ordefault",
    "dictgetint8",
    "dictgetint8ordefault",
    "dictgetkeys",
    "dictgetordefault",
    "dictgetornull",
    "dictgetroot",
    "dictgetstring",
    "dictgetstringordefault",
    "dictgetuint16",
    "dictgetuint16ordefault",
    "dictgetuint32",
    "dictgetuint32ordefault",
    "dictgetuint64",
    "dictgetuint64ordefault",
    "dictgetuint8",
    "dictgetuint8ordefault",
    "dictgetuuid",
    "dictgetuuidordefault",
    "dicthas",
    "dictisin",
    "joinget",
    "joingetornull",
];

/// Whether `name` (any case) is in the `dictGet*`/`joinGet*` family —
/// the enumerated [`DICT_JOIN_FUNCTIONS`] list PLUS a `dictget`/
/// `joinget` prefix backstop, so a real variant this module's own
/// enumeration missed, or a future `ClickHouse` release's new
/// `dictGetX`, is still caught.
fn is_dict_or_join_function(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    DICT_JOIN_FUNCTIONS.contains(&lower.as_str())
        || lower.starts_with("dictget")
        || lower.starts_with("joinget")
}

/// Walks `expr`, collecting every bare `Expr::Identifier`/
/// `Expr::CompoundIdentifier` name (the last segment of a compound one)
/// into `idents` and setting `*has_dict_call` when any `Expr::Function`
/// call anywhere inside it is in the `dictGet*`/`joinGet*` family
/// ([`is_dict_or_join_function`]). Returns `false` the moment it reaches
/// an `Expr` shape it does not specifically model (a subquery, a lambda,
/// anything not one of the handful of composite shapes below) — the
/// caller ([`referenced_identifiers`]/[`contains_dict_or_join_call`])
/// then reports "cannot enumerate" rather than a partial, silently
/// under-counted identifier set: WS7 item C1's N2 fix (Hard Requirement 1's
/// fail-closed rule applies here too — a `default_expression` this walker
/// cannot fully see through must never be treated as "provably references
/// no masked column").
fn collect_from_expr(expr: &Expr, idents: &mut HashSet<String>, has_dict_call: &mut bool) -> bool {
    match expr {
        Expr::Identifier(ident) => {
            idents.insert(ident.value.clone());
            true
        }
        Expr::CompoundIdentifier(parts) => {
            if let Some(last) = parts.last() {
                idents.insert(last.value.clone());
            }
            true
        }
        Expr::Value(_) => true,
        Expr::Function(f) => {
            if is_dict_or_join_function(&f.name.to_string()) {
                *has_dict_call = true;
            }
            match &f.args {
                FunctionArguments::None => true,
                FunctionArguments::List(list) => list.args.iter().all(|arg| match arg {
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(e))
                    | FunctionArg::Named {
                        arg: FunctionArgExpr::Expr(e),
                        ..
                    } => collect_from_expr(e, idents, has_dict_call),
                    _ => false,
                }),
                FunctionArguments::Subquery(_) => false,
            }
        }
        Expr::BinaryOp { left, right, .. } => {
            collect_from_expr(left, idents, has_dict_call)
                && collect_from_expr(right, idents, has_dict_call)
        }
        Expr::UnaryOp { expr: inner, .. }
        | Expr::Nested(inner)
        | Expr::IsNull(inner)
        | Expr::IsNotNull(inner)
        | Expr::Cast { expr: inner, .. } => collect_from_expr(inner, idents, has_dict_call),
        Expr::Between {
            expr: inner,
            low,
            high,
            ..
        } => {
            collect_from_expr(inner, idents, has_dict_call)
                && collect_from_expr(low, idents, has_dict_call)
                && collect_from_expr(high, idents, has_dict_call)
        }
        Expr::Like {
            expr: inner,
            pattern,
            ..
        }
        | Expr::ILike {
            expr: inner,
            pattern,
            ..
        } => {
            collect_from_expr(inner, idents, has_dict_call)
                && collect_from_expr(pattern, idents, has_dict_call)
        }
        Expr::InList {
            expr: inner, list, ..
        } => {
            collect_from_expr(inner, idents, has_dict_call)
                && list
                    .iter()
                    .all(|item| collect_from_expr(item, idents, has_dict_call))
        }
        _ => false,
    }
}

/// Parses `expr_text` as a standalone `Expr` (same `GenericDialect`/
/// `parse_expr` entry point [`validate_row_filter_expr`] uses, WS7 item
/// C1) and collects every bare column identifier referenced anywhere
/// inside it. `None` when `expr_text` fails to parse at all, OR when it
/// parses but contains a shape [`collect_from_expr`] does not model —
/// both are "cannot prove this expression's column references", so both
/// fail closed identically (see [`collect_from_expr`]'s own doc comment).
/// Used by [`crate::policy_engine`]'s transitive mask closure to decide
/// whether a `ClickHouse` `ALIAS`/`MATERIALIZED`/`DEFAULT` column's
/// `default_expression` derives from an already-masked column.
#[must_use]
pub fn referenced_identifiers(expr_text: &str) -> Option<Vec<String>> {
    let dialect = sqlparser::dialect::GenericDialect {};
    let mut parser = Parser::new(&dialect).try_with_sql(expr_text).ok()?;
    let expr = parser.parse_expr().ok()?;
    if !parser.consume_token(&sqlparser::tokenizer::Token::EOF) {
        return None;
    }
    let mut idents = HashSet::new();
    let mut has_dict_call = false;
    if !collect_from_expr(&expr, &mut idents, &mut has_dict_call) {
        return None;
    }
    Some(idents.into_iter().collect())
}

/// Whether `expr_text` (parsed the same way [`referenced_identifiers`]
/// does) calls a `dictGet*`/`dictHas`/`dictIsIn`/`joinGet*` function
/// anywhere inside it (WS7 item C1, N5). An `expr_text` that fails to
/// parse, or parses but contains a shape [`collect_from_expr`] does not
/// model, already returns `true` — [`crate::policy_engine`]'s own
/// `derives_from_masked` branch already fails closed (masks the column)
/// on `referenced_identifiers` returning `None` — so this function itself
/// only has to decide the PARSES-and-fully-enumerable case.
#[must_use]
pub fn contains_dict_or_join_call(expr_text: &str) -> bool {
    let dialect = sqlparser::dialect::GenericDialect {};
    let Some(mut parser) = Parser::new(&dialect).try_with_sql(expr_text).ok() else {
        return true;
    };
    let Ok(expr) = parser.parse_expr() else {
        return true;
    };
    if !parser.consume_token(&sqlparser::tokenizer::Token::EOF) {
        return true; // trailing input after the expression — fail closed
    }
    let mut idents = HashSet::new();
    let mut has_dict_call = false;
    if !collect_from_expr(&expr, &mut idents, &mut has_dict_call) {
        return true;
    }
    has_dict_call
}

#[cfg(test)]
mod default_expression_analysis {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::{contains_dict_or_join_call, referenced_identifiers};

    #[test]
    fn referenced_identifiers_finds_a_simple_function_call_argument() {
        let mut refs = referenced_identifiers("lower(email)").unwrap();
        refs.sort();
        assert_eq!(refs, vec!["email".to_owned()]);
    }

    #[test]
    fn referenced_identifiers_finds_every_identifier_in_a_binary_expression() {
        let mut refs = referenced_identifiers("sipHash64(email_lc)").unwrap();
        refs.sort();
        assert_eq!(refs, vec!["email_lc".to_owned()]);
    }

    #[test]
    fn referenced_identifiers_is_none_for_unparseable_text() {
        assert!(referenced_identifiers("??? not valid sql").is_none());
    }

    #[test]
    fn contains_dict_or_join_call_is_true_for_a_dict_get_call() {
        assert!(contains_dict_or_join_call(
            "dictGet('db.crm_dict', 'email', id)"
        ));
    }

    #[test]
    fn contains_dict_or_join_call_is_true_for_a_join_get_call() {
        assert!(contains_dict_or_join_call(
            "joinGet('db.join_table', 'email', id)"
        ));
    }

    #[test]
    fn contains_dict_or_join_call_is_false_for_an_ordinary_function_call() {
        assert!(!contains_dict_or_join_call("lower(email)"));
    }

    #[test]
    fn contains_dict_or_join_call_fails_closed_on_unparseable_text() {
        assert!(contains_dict_or_join_call("??? not valid sql"));
    }
}

pub(crate) fn canonical_object_name(name: &ObjectName) -> String {
    canonicalize(&object_name_parts(name))
}

/// The parts of `name`, lower-cased — the ONE place an `ObjectName`
/// becomes the strings [`canonicalize`] works on.
fn object_name_parts(name: &ObjectName) -> Vec<String> {
    name.0
        .iter()
        .filter_map(ObjectNamePart::as_ident)
        .map(|ident| ident.value.to_ascii_lowercase())
        .collect()
}

/// Read-only classification pass, run via `sqlparser`'s own derived
/// `Visit` traversal so every `TableFactor` and `Expr::Function`
/// anywhere in the statement is reached — including inside an
/// `EXPLAIN`'s wrapped statement (`Statement::Explain`'s own `Visit`
/// impl recurses into its boxed inner `Statement`, so no separate
/// unwrap step is needed here), a CTE body, or a subquery — without a
/// hand-written match over every nesting shape.
struct Classifier<'a> {
    permissions: &'a [String],
    has_any_obligation: bool,
}

impl Visitor for Classifier<'_> {
    type Break = RewriteError;

    fn pre_visit_table_factor(&mut self, table_factor: &TableFactor) -> ControlFlow<RewriteError> {
        let TableFactor::Table { name, args, .. } = table_factor else {
            return ControlFlow::Continue(());
        };
        if args.is_some() {
            let called = name.to_string();
            let lower = called.to_ascii_lowercase();
            if !ALLOWED_TABLE_FUNCTIONS.contains(&lower.as_str()) {
                return ControlFlow::Break(RewriteError::TableFunctionDenied { name: called });
            }
            return ControlFlow::Continue(());
        }
        let canonical = canonical_object_name(name);
        if is_sensitive_system_table(&canonical)
            && !self.permissions.iter().any(|p| p == "audit:read")
        {
            return ControlFlow::Break(RewriteError::SensitiveSystemTable { table: canonical });
        }
        // No permissions exception here, unlike the system tables above:
        // an internal console object is refused for every principal.
        if is_internal_console_table(&canonical) {
            return ControlFlow::Break(RewriteError::ConsoleInternalTable { table: canonical });
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<RewriteError> {
        if let Expr::Function(f) = expr {
            let called = f.name.to_string();
            if self.has_any_obligation && is_dict_or_join_function(&called) {
                return ControlFlow::Break(RewriteError::DictOrJoinFunctionDenied { name: called });
            }
        }
        ControlFlow::Continue(())
    }
}

/// Classifies `sql` for a principal carrying `permissions`, refusing:
/// a table-function call not on the (empty) [`ALLOWED_TABLE_FUNCTIONS`]
/// allowlist; a [`SENSITIVE_SYSTEM_TABLES`] read without `audit:read`;
/// an internal console object in [`INTERNAL_CONSOLE_TABLE_PREFIXES`]
/// (for every principal, with no permission exception); and, when
/// `has_any_obligation` is `true`, any `dictGet*`/`joinGet*` family call
/// anywhere in the statement (see [`is_dict_or_join_function`] and
/// [`DICT_JOIN_FUNCTIONS`]'s own doc comment for why the whole family,
/// not just the tables this query's `FROM` names).
///
/// # Errors
/// [`RewriteError::Unparseable`] if `sql` does not parse;
/// [`RewriteError::TableFunctionDenied`], [`RewriteError::SensitiveSystemTable`],
/// [`RewriteError::ConsoleInternalTable`], or
/// [`RewriteError::DictOrJoinFunctionDenied`] per the rules above.
pub fn classify_statement_for_principal(
    sql: &str,
    dialect: &dyn Dialect,
    permissions: &[String],
    has_any_obligation: bool,
) -> Result<(), RewriteError> {
    let statements = Parser::parse_sql(dialect, sql).map_err(|_| RewriteError::Unparseable)?;
    let mut classifier = Classifier {
        permissions,
        has_any_obligation,
    };
    for stmt in &statements {
        if let ControlFlow::Break(err) = stmt.visit(&mut classifier) {
            return Err(err);
        }
    }
    Ok(())
}

/// [`classify_statement_for_principal`] with no principal context — the
/// correct default for a caller with no `permissions`/obligation
/// information at all (`has_any_obligation: false` matches "a principal
/// with no obligation anywhere is unaffected").
///
/// # Errors
/// Same as [`classify_statement_for_principal`].
pub fn classify_statement(sql: &str, dialect: &dyn Dialect) -> Result<(), RewriteError> {
    classify_statement_for_principal(sql, dialect, &[], false)
}

/// Resolves a table's engine and (for a view) its defining SQL, so
/// [`classify_views`] can tell a view reading a governed table from an
/// ordinary one. The real implementation (Phase C) queries `SELECT
/// engine, create_table_query FROM system.tables WHERE (database,
/// name) = (...)`; `NoViews` (WS7 item B6) implements this as "nothing is
/// ever a view", for a caller with no catalog access at all.
pub trait SystemTablesCatalog {
    /// `(engine, create_table_query)` for `table` (canonical
    /// `"schema.table"`), or `None` if the table is unknown to the
    /// catalog.
    fn engine_and_definition(&self, table: &str) -> Option<(String, Option<String>)>;
}

/// Refuses `sql` if it reads a view (`engine` `"View"` or
/// `"MaterializedView"`) whose OWN defining query touches any table in
/// `obligated_tables` — the view is never inlined or itself
/// substituted (WS7 plan, Hard Requirement 4): a view definition is
/// authored independently of this module's own obligations map, so
/// this module cannot prove the view's own `SELECT` doesn't re-expose
/// a masked column or bypass a row filter by construction; refusing the
/// whole query is the only fail-closed option.
///
/// # Errors
/// [`RewriteError::Unparseable`] if `sql` does not parse;
/// [`RewriteError::ViewOverGovernedTable`] if such a view is read.
#[allow(
    clippy::implicit_hasher,
    reason = "this crate never builds a HashSet<String> with a non-default \
              hasher; see the matching allow on substitute_governed_tables"
)]
pub fn classify_views(
    sql: &str,
    dialect: &dyn Dialect,
    catalog: &dyn SystemTablesCatalog,
    obligated_tables: &HashSet<String>,
) -> Result<(), RewriteError> {
    let tables = referenced_tables(sql, dialect).ok_or(RewriteError::Unparseable)?;
    for table in &tables {
        let Some((engine, definition)) = catalog.engine_and_definition(table) else {
            continue;
        };
        if engine != "View" && engine != "MaterializedView" {
            continue;
        }
        let Some(def_sql) = definition else { continue };
        let Some(def_tables) = referenced_tables(&def_sql, dialect) else {
            continue;
        };
        if def_tables.iter().any(|t| obligated_tables.contains(t)) {
            return Err(RewriteError::ViewOverGovernedTable {
                view: table.clone(),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod refusals {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::collections::HashMap;

    use sqlparser::dialect::ClickHouseDialect;

    use super::{
        RewriteError, SystemTablesCatalog, classify_statement, classify_statement_for_principal,
        classify_views,
    };

    /// The full, real `ClickHouse` table-function name list — confirmed
    /// live (`SELECT name FROM system.table_functions ORDER BY name`)
    /// against a `ClickHouse` 26.7.3.19 instance, per the WS7 plan's own
    /// WS7 item B5 header. Every one of these must be refused since
    /// [`super::ALLOWED_TABLE_FUNCTIONS`] is empty.
    const ALL_TABLE_FUNCTIONS_CONFIRMED_LIVE: &[&str] = &[
        "SQLStandardValues",
        "arrowFlight",
        "arrowflight",
        "azureBlobStorage",
        "azureBlobStorageCluster",
        "cluster",
        "clusterAllReplicas",
        "cosn",
        "deltaLake",
        "deltaLakeAzure",
        "deltaLakeAzureCluster",
        "deltaLakeCluster",
        "deltaLakeLocal",
        "deltaLakeS3",
        "deltaLakeS3Cluster",
        "dictionary",
        "eval",
        "executable",
        "file",
        "fileCluster",
        "filesystem",
        "format",
        "fuzzJSON",
        "fuzzQuery",
        "gcs",
        "generateRandom",
        "generateSeries",
        "generate_series",
        "hdfs",
        "hdfsCluster",
        "hive",
        "hudi",
        "hudiCluster",
        "iceberg",
        "icebergAzure",
        "icebergAzureCluster",
        "icebergCluster",
        "icebergHDFS",
        "icebergHDFSCluster",
        "icebergLocal",
        "icebergLocalCluster",
        "icebergS3",
        "icebergS3Cluster",
        "input",
        "jdbc",
        "loop",
        "merge",
        "mergeTreeAnalyzeIndexes",
        "mergeTreeAnalyzeIndexesUUID",
        "mergeTreeIndex",
        "mergeTreeProjection",
        "mergeTreeTextIndex",
        "mongodb",
        "mysql",
        "null",
        "numbers",
        "numbers_mt",
        "odbc",
        "oss",
        "paimon",
        "paimonAzure",
        "paimonAzureCluster",
        "paimonCluster",
        "paimonHDFS",
        "paimonHDFSCluster",
        "paimonLocal",
        "paimonS3",
        "paimonS3Cluster",
        "postgresql",
        "primes",
        "prometheusQuery",
        "prometheusQueryRange",
        "redis",
        "remote",
        "remoteSecure",
        "s3",
        "s3Cluster",
        "sqlite",
        "timeSeriesData",
        "timeSeriesMetrics",
        "timeSeriesSamples",
        "timeSeriesSelector",
        "timeSeriesTags",
        "url",
        "urlCluster",
        "values",
        "view",
        "viewExplain",
        "viewIfPermitted",
        "ytsaurus",
        "zeros",
        "zeros_mt",
    ];

    /// The full, real `dictGet*`/`dictHas`/`dictIsIn`/`joinGet*` family
    /// — confirmed live against the same instance, per the WS7 plan's
    /// WS7 item B5 header.
    const DICT_JOIN_FUNCTIONS_CONFIRMED_LIVE: &[&str] = &[
        "dictGet",
        "dictGetAll",
        "dictGetChildren",
        "dictGetDate",
        "dictGetDateOrDefault",
        "dictGetDateTime",
        "dictGetDateTimeOrDefault",
        "dictGetDescendants",
        "dictGetFloat32",
        "dictGetFloat32OrDefault",
        "dictGetFloat64",
        "dictGetFloat64OrDefault",
        "dictGetHierarchy",
        "dictGetIPv4",
        "dictGetIPv4OrDefault",
        "dictGetIPv6",
        "dictGetIPv6OrDefault",
        "dictGetInt16",
        "dictGetInt16OrDefault",
        "dictGetInt32",
        "dictGetInt32OrDefault",
        "dictGetInt64",
        "dictGetInt64OrDefault",
        "dictGetInt8",
        "dictGetInt8OrDefault",
        "dictGetKeys",
        "dictGetOrDefault",
        "dictGetOrNull",
        "dictGetRoot",
        "dictGetString",
        "dictGetStringOrDefault",
        "dictGetUInt16",
        "dictGetUInt16OrDefault",
        "dictGetUInt32",
        "dictGetUInt32OrDefault",
        "dictGetUInt64",
        "dictGetUInt64OrDefault",
        "dictGetUInt8",
        "dictGetUInt8OrDefault",
        "dictGetUUID",
        "dictGetUUIDOrDefault",
        "dictHas",
        "dictIsIn",
        "joinGet",
        "joinGetOrNull",
    ];

    #[test]
    fn refuses_every_real_table_function_the_allowlist_does_not_name() {
        for name in ALL_TABLE_FUNCTIONS_CONFIRMED_LIVE {
            let sql = format!("SELECT * FROM {name}('arg1', 'arg2')");
            let err = classify_statement(&sql, &ClickHouseDialect {}).unwrap_err();
            assert!(
                matches!(err, RewriteError::TableFunctionDenied { .. }),
                "name={name}"
            );
        }
    }

    #[test]
    fn refuses_merge_which_reads_tables_by_regex() {
        let err = classify_statement(
            "SELECT * FROM merge('silver', '^customers')",
            &ClickHouseDialect {},
        )
        .unwrap_err();
        assert!(matches!(err, RewriteError::TableFunctionDenied { .. }));
    }

    #[test]
    fn refuses_view_which_embeds_an_arbitrary_query_as_a_table() {
        // sqlparser 0.62.0 does not parse a bare (unparenthesized)
        // SELECT as a table-function argument at all (verified: this
        // exact string fails with "Expected: ), found: email") -- a
        // plan-stale detail (the plan's own illustrative test expected
        // TableFunctionDenied), but the outcome Hard Requirement 2
        // actually cares about -- refused, never silently passed
        // through -- holds regardless of which error variant it is.
        let err = classify_statement(
            "SELECT * FROM view(SELECT email FROM silver.customers)",
            &ClickHouseDialect {},
        )
        .unwrap_err();
        assert!(matches!(err, RewriteError::Unparseable));
    }

    #[test]
    fn refuses_executable_which_runs_a_script() {
        let err = classify_statement(
            "SELECT * FROM executable('script.py', 'CSV', 'x Int32')",
            &ClickHouseDialect {},
        )
        .unwrap_err();
        assert!(matches!(err, RewriteError::TableFunctionDenied { .. }));
    }

    #[test]
    fn refuses_input_which_was_on_neither_the_old_denylist_nor_commonly_discussed() {
        let err = classify_statement("SELECT * FROM input('x Int32')", &ClickHouseDialect {})
            .unwrap_err();
        assert!(matches!(err, RewriteError::TableFunctionDenied { .. }));
    }

    #[test]
    fn refuses_query_log_without_audit_read() {
        let err = classify_statement_for_principal(
            "SELECT query FROM system.query_log",
            &ClickHouseDialect {},
            &["catalog:read".to_owned()],
            false,
        )
        .unwrap_err();
        assert!(matches!(err, RewriteError::SensitiveSystemTable { .. }));
    }

    #[test]
    fn allows_query_log_with_audit_read() {
        assert!(
            classify_statement_for_principal(
                "SELECT query FROM system.query_log",
                &ClickHouseDialect {},
                &["audit:read".to_owned()],
                false,
            )
            .is_ok()
        );
    }

    #[test]
    fn allows_ordinary_system_columns_without_audit_read() {
        assert!(
            classify_statement_for_principal(
                "SELECT name FROM system.columns",
                &ClickHouseDialect {},
                &[],
                false
            )
            .is_ok()
        );
    }

    /// SEC-20 follow-up (console internal tables, finding 2026-11-28):
    /// the fixed, non-leaking sentence a user SQL surface must surface for
    /// an internal-console-object refusal. Kept as a literal here so a
    /// change to the route-facing message is a visible test failure, not
    /// a silent drift.
    const CONSOLE_INTERNAL_SENTENCE: &str =
        "this table is internal to the console and cannot be queried";

    /// The internal console objects a user SQL surface must never read,
    /// in the forms the finding confirmed on staging plus every nesting
    /// shape the classifier's derived `Visit` walk must descend into.
    const INTERNAL_SQL_FORMS: &[&str] = &[
        "SELECT * FROM console.chat_session",
        "SELECT * FROM `console`.`chat_session`",
        "SELECT * FROM lake.`bronze_meta.dataset_catalog`",
        "SELECT * FROM lake.`bronze_meta_sec.dataset_catalog`",
        "SELECT * FROM bronze_meta.dataset_catalog",
        "SELECT * FROM lake.`console.chat_session`",
        "SELECT * FROM x.console.chat_session",
        "WITH c AS (SELECT * FROM console.chat_session) SELECT * FROM c",
        "SELECT * FROM (SELECT * FROM console.chat_session) AS s",
        "SELECT a.* FROM bronze.orders AS a JOIN console.chat_session AS b ON a.id = b.id",
        "SELECT id FROM console.chat_session UNION ALL SELECT id FROM silver.customers",
        "EXPLAIN SELECT * FROM console.chat_session",
    ];

    fn assert_console_internal_refused(
        sql: &str,
        permissions: &[String],
        has_obligation: bool,
        principal: &str,
    ) {
        let err = classify_statement_for_principal(
            sql,
            &ClickHouseDialect {},
            permissions,
            has_obligation,
        )
        .unwrap_err();
        assert!(
            matches!(err, RewriteError::ConsoleInternalTable { .. }),
            "principal={principal} sql={sql}: expected ConsoleInternalTable, got {err:?}"
        );
        assert_eq!(
            crate::policy_engine::refusal_message(&err),
            CONSOLE_INTERNAL_SENTENCE,
            "principal={principal} sql={sql}: wrong or missing refusal, got {err:?}"
        );
        assert_eq!(
            err.to_string(),
            CONSOLE_INTERNAL_SENTENCE,
            "principal={principal} sql={sql}: RewriteError Display must be the fixed sentence"
        );
    }

    #[test]
    fn refuses_internal_console_tables_for_a_plain_principal() {
        for sql in INTERNAL_SQL_FORMS {
            assert_console_internal_refused(sql, &[], false, "plain principal");
        }
    }

    #[test]
    fn refuses_internal_console_tables_even_with_wildcard_and_audit_read() {
        let permissions = ["*:*".to_owned(), "audit:read".to_owned()];
        for sql in INTERNAL_SQL_FORMS {
            assert_console_internal_refused(sql, &permissions, true, "*:* + audit:read principal");
        }
    }

    /// The API's `ClickHouse` session default database is `default`, not
    /// `console`, so an UNQUALIFIED `chat_session` resolves to
    /// `default.chat_session`, not an internal console object, and must stay
    /// readable. The anchors (verified against this branch): `config.rs`
    /// defaults `CH_URL` to `http://localhost:18123` and `CH_USER` to
    /// `default` (`src/config.rs:2159-2160`); compose sets
    /// `CLICKHOUSE_DB: ${CH_DB:-default}` (`docker-compose.yml:129`); and
    /// `lakehouse-clickhouse`'s `query_with_options`/`query_with_settings`
    /// send no `database` parameter, only settings and bound `param_*` pairs
    /// (`lakehouse-clickhouse/src/lib.rs:401-470`). A two-part
    /// `bronze_meta.dataset_catalog` carries its own schema and canonicalises
    /// to a denied name, so it is refused without any catalog prefix.
    /// If that default ever becomes `console`, unqualified names resolve into
    /// the denied set and this test MUST be revisited.
    #[test]
    fn allows_unqualified_chat_session_but_refuses_unqualified_bronze_meta_catalog() {
        assert!(
            classify_statement_for_principal(
                "SELECT * FROM chat_session",
                &ClickHouseDialect {},
                &[],
                false
            )
            .is_ok(),
            "default.chat_session is not an internal console object"
        );
        assert_console_internal_refused(
            "SELECT * FROM bronze_meta.dataset_catalog",
            &[],
            false,
            "plain principal",
        );
    }

    #[test]
    fn allows_normal_lake_bronze_silver_gold_and_system_columns() {
        let privileged = ["*:*".to_owned(), "audit:read".to_owned()];
        for sql in [
            "SELECT * FROM lake.orders",
            "SELECT * FROM bronze.orders",
            "SELECT * FROM silver.customers",
            "SELECT * FROM gold.revenue",
            "SELECT name FROM system.columns",
        ] {
            assert!(
                classify_statement_for_principal(sql, &ClickHouseDialect {}, &[], false).is_ok(),
                "ordinary table must stay allowed: {sql}"
            );
            assert!(
                classify_statement_for_principal(sql, &ClickHouseDialect {}, &privileged, true)
                    .is_ok(),
                "ordinary table must stay allowed for a privileged principal: {sql}"
            );
        }
    }

    #[test]
    fn explain_unwraps_to_the_inner_statement_for_classification() {
        let err = classify_statement(
            "EXPLAIN SELECT * FROM remote('h', 'db', 't')",
            &ClickHouseDialect {},
        )
        .unwrap_err();
        assert!(matches!(err, RewriteError::TableFunctionDenied { .. }));
    }

    #[test]
    fn refuses_dict_get_in_a_projection_when_the_principal_has_any_obligation() {
        let sql = "SELECT dictGet('db.users_dict', 'email', toUInt64(1)) AS e";
        let err =
            classify_statement_for_principal(sql, &ClickHouseDialect {}, &[], true).unwrap_err();
        assert!(matches!(err, RewriteError::DictOrJoinFunctionDenied { .. }));
    }

    #[test]
    fn allows_dict_get_when_the_principal_has_no_obligation_anywhere() {
        let sql = "SELECT dictGet('db.public_dict', 'label', toUInt64(1)) AS e";
        assert!(classify_statement_for_principal(sql, &ClickHouseDialect {}, &[], false).is_ok());
    }

    #[test]
    fn refuses_every_dict_get_variant_and_dict_has_dict_is_in_when_the_principal_has_any_obligation()
     {
        for fname in DICT_JOIN_FUNCTIONS_CONFIRMED_LIVE {
            let sql = format!("SELECT {fname}('db.d', 'k', toUInt64(1))");
            let err = classify_statement_for_principal(&sql, &ClickHouseDialect {}, &[], true)
                .unwrap_err();
            assert!(
                matches!(err, RewriteError::DictOrJoinFunctionDenied { .. }),
                "fname={fname}"
            );
        }
    }

    #[test]
    fn refuses_a_dict_get_prefixed_name_not_individually_enumerated() {
        let err = classify_statement_for_principal(
            "SELECT dictGetSomeFutureVariant('db.d', 'k', 1)",
            &ClickHouseDialect {},
            &[],
            true,
        )
        .unwrap_err();
        assert!(matches!(err, RewriteError::DictOrJoinFunctionDenied { .. }));
    }

    #[test]
    fn refuses_join_get_when_the_principal_has_any_obligation() {
        let err = classify_statement_for_principal(
            "SELECT joinGet('db.join_table', 'email', 1)",
            &ClickHouseDialect {},
            &[],
            true,
        )
        .unwrap_err();
        assert!(matches!(err, RewriteError::DictOrJoinFunctionDenied { .. }));
    }

    struct FakeSystemTablesCatalog {
        views: HashMap<String, String>,
    }

    impl FakeSystemTablesCatalog {
        fn new() -> Self {
            Self {
                views: HashMap::new(),
            }
        }

        fn with_view(mut self, name: &str, definition: &str) -> Self {
            self.views.insert(name.to_owned(), definition.to_owned());
            self
        }
    }

    impl SystemTablesCatalog for FakeSystemTablesCatalog {
        fn engine_and_definition(&self, table: &str) -> Option<(String, Option<String>)> {
            self.views
                .get(table)
                .map(|def| ("View".to_owned(), Some(def.clone())))
        }
    }

    #[test]
    fn refuses_a_view_whose_definition_reads_a_governed_table() {
        let catalog = FakeSystemTablesCatalog::new().with_view(
            "serving.v_customers",
            "SELECT id, email FROM silver.customers",
        );
        let obligated = std::collections::HashSet::from(["silver.customers".to_owned()]);
        let err = classify_views(
            "SELECT * FROM serving.v_customers",
            &ClickHouseDialect {},
            &catalog,
            &obligated,
        )
        .unwrap_err();
        assert!(matches!(err, RewriteError::ViewOverGovernedTable { .. }));
    }

    #[test]
    fn allows_a_view_whose_definition_reads_no_governed_table() {
        let catalog = FakeSystemTablesCatalog::new()
            .with_view("serving.v_public", "SELECT id FROM silver.orders_enriched");
        let obligated = std::collections::HashSet::from(["silver.customers".to_owned()]);
        assert!(
            classify_views(
                "SELECT * FROM serving.v_public",
                &ClickHouseDialect {},
                &catalog,
                &obligated,
            )
            .is_ok()
        );
    }
}

/// Supplies obligations for `(table, principal_roles)`. Implemented by
/// `policy_engine` in Phase C; kept as a trait so this module's own
/// tests run with zero database/`ClickHouse` dependency.
pub trait ObligationsSource {
    /// The mask/row-filter obligations `table` carries for a principal
    /// holding `principal_roles`, or `None` if none apply.
    fn obligations_for(&self, table: &str, principal_roles: &[String]) -> Option<TableObligations>;
    /// N5: whether ANY authored policy names ANY role in
    /// `principal_roles`, for ANY table — not only the tables the
    /// CURRENT query references. Needed because a `dictGet`/`joinGet`
    /// call names no table syntactically at all; [`enforce`] cannot
    /// know whether the dictionary/join-table it reads is backed by a
    /// governed table, so it refuses the whole family whenever this is
    /// `true`, rather than attempting to trace an unreachable source.
    fn has_any_obligation(&self, principal_roles: &[String]) -> bool;
}

/// A [`SystemTablesCatalog`] that reports every table as "not a view" —
/// for a caller with no `system.tables` access at all (or a test that
/// does not exercise the view-refusal path). `policy_engine::PrefetchedViews`
/// (WS7 item C1) is the real production `SystemTablesCatalog`
/// `routes::query::run` uses (it genuinely resolves `system.tables`), so
/// this stays test-only in the current call graph.
#[allow(
    dead_code,
    reason = "only a #[cfg(test)] caller exists in this commit (this module's own \
              enforce_tests); policy_engine::PrefetchedViews is the real \
              production SystemTablesCatalog every non-test caller uses"
)]
pub struct NoViews;

impl SystemTablesCatalog for NoViews {
    fn engine_and_definition(&self, _table: &str) -> Option<(String, Option<String>)> {
        None
    }
}

/// The one entry point Phase C calls. Order: (1) classify (table
/// functions — an ALLOWLIST, N5 — sensitive `system.*`, and
/// `dictGet*`/`joinGet*` whenever `obligations_source.has_any_obligation`
/// is true, N5 — refuses before touching per-table obligations at all);
/// (2) resolve every referenced table via [`referenced_tables`], look
/// each up in `obligations_source`, and build the obligations map
/// [`substitute_governed_tables`] needs; (3) [`classify_views`] over the
/// SAME table list, refusing a view reading a governed table; (4)
/// [`substitute_governed_tables`], with `placeholders` expanded from the
/// real calling principal. `sql` is never returned unmodified after a
/// step that could not fully verify it — a query touching no governed
/// table and no refused construct passes through byte-for-byte
/// (`Statement::to_string()`'s own re-serialization), everything else
/// is rewritten or refused.
///
/// `engine` says which engine's SQL the rewrite is written in
/// (`DATA-21` D1) and reaches [`substitute_governed_tables`], the step
/// that writes the derived table's own text.
///
/// # Errors
/// See [`classify_statement_for_principal`], [`classify_views`], and
/// [`substitute_governed_tables`] — every error any of those three can
/// return, `enforce` can return.
pub fn enforce(
    sql: &str,
    dialect: &dyn Dialect,
    engine: Engine,
    principal_roles: &[String],
    placeholders: &PlaceholderValues,
    obligations_source: &dyn ObligationsSource,
    views_catalog: &dyn SystemTablesCatalog,
) -> Result<String, RewriteError> {
    let has_any_obligation = obligations_source.has_any_obligation(principal_roles);
    // No permissions, explicitly: the governed SQL surfaces (Query Studio,
    // dashboards, embeds, alerts, Gold export) never read the
    // SENSITIVE_SYSTEM_TABLES — the audit pages are the path to that data.
    // This used to pass `principal_roles` here, into a parameter that
    // compares entries with the literal permission "audit:read"; a role
    // name never equals that, so the tables were always refused anyway.
    // Passing an empty list states the rule instead of relying on a type
    // mix-up (decision 2026-09-27, plan §8 item 3).
    classify_statement_for_principal(sql, dialect, &[], has_any_obligation)?;
    let keys = referenced_table_keys(sql, dialect).ok_or(RewriteError::Unparseable)?;
    let mut obligations = HashMap::new();
    for key in &keys {
        if let Some(obl) = obligations_source.obligations_for(&key.short, principal_roles) {
            obligations.insert(key.short.clone(), obl);
        }
        // `BI-44` slice 2: keep the catalog-scoped obligation under its own
        // key too. `substitute_governed_tables` merges the two when both
        // apply, and fails closed if they disagree about the real columns.
        if key.full != key.short
            && let Some(obl) = obligations_source.obligations_for(&key.full, principal_roles)
        {
            obligations.insert(key.full.clone(), obl);
        }
    }
    let mut obligated: HashSet<String> = obligations.keys().cloned().collect();
    // A view is classified by short keys (the shape `system.tables` holds),
    // so a catalog-scoped obligation must also mark its short key there.
    obligated.extend(
        keys.iter()
            .filter(|key| obligations.contains_key(&key.full))
            .map(|key| key.short.clone()),
    );
    classify_views(sql, dialect, views_catalog, &obligated)?;
    substitute_governed_tables(sql, dialect, engine, &obligations, placeholders)
}

#[cfg(test)]
mod enforce_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use sqlparser::dialect::ClickHouseDialect;

    use super::{
        Engine, NoViews, ObligationsSource, PlaceholderValues, RewriteError, TableObligations,
        enforce,
    };

    struct FakeObligations {
        any: bool,
    }

    impl ObligationsSource for FakeObligations {
        fn obligations_for(&self, table: &str, _roles: &[String]) -> Option<TableObligations> {
            (table == "silver.customers").then(|| TableObligations {
                mask: vec!["email".to_owned()],
                row_filter: None,
                real_columns: Some(vec!["id".to_owned(), "email".to_owned()]),
            })
        }

        fn has_any_obligation(&self, _roles: &[String]) -> bool {
            self.any
        }
    }

    /// Every single-quoted literal of `sql`, as the dialect decodes it.
    fn literal_values(sql: &str) -> Vec<String> {
        struct Collect(Vec<String>);
        impl sqlparser::ast::Visitor for Collect {
            type Break = ();
            fn post_visit_value(
                &mut self,
                v: &sqlparser::ast::ValueWithSpan,
            ) -> std::ops::ControlFlow<()> {
                if let sqlparser::ast::Value::SingleQuotedString(t) = &v.value {
                    self.0.push(t.clone());
                }
                std::ops::ControlFlow::Continue(())
            }
        }
        let stmts = sqlparser::parser::Parser::parse_sql(&ClickHouseDialect {}, sql).unwrap();
        let mut c = Collect(Vec::new());
        for s in &stmts {
            let _ = sqlparser::ast::Visit::visit(s, &mut c);
        }
        assert_eq!(stmts.len(), 1, "one statement in, one statement out: {sql}");
        c.0
    }

    /// `SEC` review finding from BI-18·A: a literal's value survives the
    /// rewrite unchanged, for every byte pattern in the table.
    #[test]
    fn a_literal_value_survives_the_rewrite_unchanged() {
        use lakehouse_core::ident::SqlLiteral;
        let bs = "\\";
        let values: Vec<String> = vec![
            bs.to_owned(),
            format!("{bs}{bs}"),
            format!("{bs}{bs}{bs}"),
            "'".to_owned(),
            "''".to_owned(),
            format!("{bs}'"),
            format!("'{bs}"),
            format!("a{bs}"),
            format!("{bs}a"),
            format!("a{bs}b"),
            format!("{bs}'{bs}"),
            format!("a{bs}'b"),
            format!("a'{bs}b"),
            format!("x{bs}{bs}"),
            format!("50%{bs}_x"),
            format!("{bs}%"),
            format!("{bs}_"),
            "caf\u{e9} \u{65e5}\u{672c}".to_owned(),
            format!("\u{65e5}{bs}"),
            "a\nb\tc".to_owned(),
            String::new(),
        ];
        let src = FakeObligations { any: false };
        for v in &values {
            let lit = SqlLiteral::from(v.clone()).to_string();
            let sql = format!("SELECT a FROM serving.t WHERE c IN ({lit}, 'z') AND d = {lit}");
            let out = enforce(
                &sql,
                &ClickHouseDialect {},
                Engine::ClickHouse,
                &[],
                &PlaceholderValues::none(),
                &src,
                &NoViews,
            )
            .unwrap();
            assert_eq!(
                literal_values(&out),
                vec![v.clone(), "z".to_owned(), v.clone()],
                "value changed by the rewrite: in={sql} out={out}"
            );
            // Rewriting its own output is a fixed point: nothing drifts.
            let again = enforce(
                &out,
                &ClickHouseDialect {},
                Engine::ClickHouse,
                &[],
                &PlaceholderValues::none(),
                &src,
                &NoViews,
            )
            .unwrap();
            assert_eq!(literal_values(&again), literal_values(&out));
            assert_eq!(again, out);
        }
    }

    /// The same guarantee when the statement is rewritten for a governed
    /// table (the substitution path, not the pass-through one).
    #[test]
    fn a_literal_value_survives_a_governed_rewrite_unchanged() {
        use lakehouse_core::ident::SqlLiteral;
        let src = FakeObligations { any: true };
        for v in ["\\", "a\\", "\\'", "\\\\'x", "50%\\_"] {
            let lit = SqlLiteral::from(v).to_string();
            let sql = format!("SELECT id FROM silver.customers WHERE id = {lit} AND email != 'q'");
            let out = enforce(
                &sql,
                &ClickHouseDialect {},
                Engine::ClickHouse,
                &[],
                &PlaceholderValues::none(),
                &src,
                &NoViews,
            )
            .unwrap();
            assert!(out.contains("replaceRegexpOne"), "{out}");
            let lits = literal_values(&out);
            assert!(lits.contains(&v.to_owned()), "{out}");
            assert!(lits.contains(&"q".to_owned()), "{out}");
        }
    }

    #[test]
    fn a_query_touching_no_governed_table_passes_through_unchanged() {
        let src = FakeObligations { any: true };
        let out = enforce(
            "SELECT 1",
            &ClickHouseDialect {},
            Engine::ClickHouse,
            &[],
            &PlaceholderValues::none(),
            &src,
            &NoViews,
        )
        .unwrap();
        assert_eq!(out, "SELECT 1");
    }

    /// Decision 2026-09-27: governed surfaces never read the sensitive
    /// system tables. Before, `enforce` passed ROLE names where the
    /// classifier expects PERMISSIONS, so a role literally named
    /// "audit:read" would have been let through; now it is not.
    #[test]
    fn a_sensitive_system_table_is_refused_whatever_the_role_names() {
        let src = FakeObligations { any: false };
        for roles in [
            vec![],
            vec!["audit:read".to_owned()],
            vec!["Platform Admin".to_owned()],
        ] {
            let err = enforce(
                "SELECT * FROM system.query_log",
                &ClickHouseDialect {},
                Engine::ClickHouse,
                &roles,
                &PlaceholderValues::none(),
                &src,
                &NoViews,
            )
            .unwrap_err();
            assert!(
                matches!(err, RewriteError::SensitiveSystemTable { .. }),
                "{roles:?}: {err:?}"
            );
        }
    }

    #[test]
    fn a_query_touching_a_governed_table_is_substituted() {
        let src = FakeObligations { any: true };
        let out = enforce(
            "SELECT * FROM silver.customers",
            &ClickHouseDialect {},
            Engine::ClickHouse,
            &[],
            &PlaceholderValues::none(),
            &src,
            &NoViews,
        )
        .unwrap();
        assert!(out.contains("replaceRegexpOne(toString(`email`)"));
    }

    /// The bypass this closes: a policy on `silver.customers` must bind a
    /// read of the same table through a `DataLakeCatalog` database.
    #[test]
    fn a_governed_table_read_through_a_data_lake_catalog_database_is_substituted() {
        let src = FakeObligations { any: true };
        let out = enforce(
            "SELECT email FROM icecat_silver.`silver.customers`",
            &ClickHouseDialect {},
            Engine::ClickHouse,
            &[],
            &PlaceholderValues::none(),
            &src,
            &NoViews,
        )
        .unwrap();
        assert!(
            out.contains("replaceRegexpOne(toString(`email`)"),
            "out={out}"
        );
        // The derived table still reads the physical DataLakeCatalog name.
        assert!(
            out.contains("icecat_silver.`silver.customers`"),
            "out={out}"
        );
    }

    /// Governed, but the real columns cannot be resolved (the usual case
    /// for a `DataLakeCatalog` table today, which `system.columns` does not
    /// list): refused, never passed through unmasked.
    #[test]
    fn a_governed_data_lake_catalog_table_with_unknown_columns_is_refused() {
        struct NoColumns;
        impl ObligationsSource for NoColumns {
            fn obligations_for(&self, table: &str, _roles: &[String]) -> Option<TableObligations> {
                (table == "bronze.orders").then(|| TableObligations {
                    mask: vec!["email".to_owned()],
                    row_filter: None,
                    real_columns: None,
                })
            }

            fn has_any_obligation(&self, _roles: &[String]) -> bool {
                true
            }
        }
        let err = enforce(
            "SELECT * FROM icecat_maintenance.`bronze.orders`",
            &ClickHouseDialect {},
            Engine::ClickHouse,
            &[],
            &PlaceholderValues::none(),
            &NoColumns,
            &NoViews,
        )
        .unwrap_err();
        assert!(
            matches!(err, RewriteError::UnprovableSubstitution { ref table } if table == "bronze.orders"),
            "err={err:?}"
        );
    }

    /// An ungoverned Iceberg table stays queryable.
    #[test]
    fn an_ungoverned_data_lake_catalog_table_passes_through() {
        let src = FakeObligations { any: true };
        let sql = "SELECT * FROM icecat_maintenance.`bronze.orders`";
        let out = enforce(
            sql,
            &ClickHouseDialect {},
            Engine::ClickHouse,
            &[],
            &PlaceholderValues::none(),
            &src,
            &NoViews,
        )
        .unwrap();
        assert!(out.contains("`bronze.orders`"), "out={out}");
        assert!(!out.contains("replaceRegexpOne"), "out={out}");
    }

    #[test]
    fn a_table_function_is_refused_even_with_no_governed_table_involved() {
        let src = FakeObligations { any: false };
        assert!(
            enforce(
                "SELECT * FROM url('h', 'CSV')",
                &ClickHouseDialect {},
                Engine::ClickHouse,
                &[],
                &PlaceholderValues::none(),
                &src,
                &NoViews,
            )
            .is_err()
        );
    }

    #[test]
    fn an_unparseable_statement_is_refused() {
        let src = FakeObligations { any: false };
        assert!(
            enforce(
                "SELECT ??? garbage",
                &ClickHouseDialect {},
                Engine::ClickHouse,
                &[],
                &PlaceholderValues::none(),
                &src,
                &NoViews,
            )
            .is_err()
        );
    }

    #[test]
    fn n5_a_dict_get_call_is_refused_when_has_any_obligation_is_true_even_with_no_table_in_the_from_clause()
     {
        let src = FakeObligations { any: true };
        let err = enforce(
            "SELECT dictGet('db.d', 'email', toUInt64(1))",
            &ClickHouseDialect {},
            Engine::ClickHouse,
            &[],
            &PlaceholderValues::none(),
            &src,
            &NoViews,
        )
        .unwrap_err();
        assert!(matches!(err, RewriteError::DictOrJoinFunctionDenied { .. }));
    }

    #[test]
    fn n5_a_dict_get_call_is_allowed_when_the_principal_has_no_obligation_anywhere() {
        let src = FakeObligations { any: false };
        assert!(
            enforce(
                "SELECT dictGet('db.d', 'label', toUInt64(1))",
                &ClickHouseDialect {},
                Engine::ClickHouse,
                &[],
                &PlaceholderValues::none(),
                &src,
                &NoViews,
            )
            .is_ok()
        );
    }
}

#[cfg(test)]
mod parses_real_repository_query_shapes {
    use sqlparser::dialect::{ClickHouseDialect, GenericDialect};
    use sqlparser::parser::Parser;

    /// Every one of these strings is copied verbatim from a real call
    /// site in this repository. If `sqlparser` cannot parse one, that
    /// shape becomes a permanently refused construct (documented on
    /// [`super::REFUSED_UNPARSEABLE`] and covered by a regression test
    /// in the `refusals` module, WS7 item B5), never a silent
    /// pass-through — table substitution never runs on a statement
    /// that failed to parse at all.
    const CLICKHOUSE_SHAPES: &[&str] = &[
        // routes/ai/tools/data.rs, the dataset catalog UNION view.
        "SELECT slug,title,description,tier,table_name FROM lake.`bronze_meta.dataset_catalog` \
         UNION ALL SELECT slug,title,description,tier,table_name FROM lake.`bronze_meta_sec.dataset_catalog`",
        // A column lookup in the shape the removed text-to-SQL schema
        // context used for its DESCRIBE call, mirrored as a query.
        "SELECT name, type FROM system.columns WHERE database='serving'",
        // lakehouse-bi specs.rs's kpi_gci (backtick-qualified, two aggregates).
        "SELECT sum(data_tersedia) AS v, count() AS total FROM serving.mart_gci_readiness",
        // lakehouse-bi specs.rs's kpi_event (ORDER BY + LIMIT on an aggregate query).
        "SELECT tahun, count() AS n FROM serving.mart_event ORDER BY tahun DESC LIMIT 1",
        // gold_export.rs's select_projection DateTime cast; FORMAT JSON is
        // handled by WS7 item B5's pre-split, so the parser only ever sees this.
        "SELECT toString(toTimeZone(`created_at`, 'UTC')) AS `created_at`, `id` FROM silver.orders_enriched \
         ORDER BY `id` LIMIT 500 OFFSET 0",
        // query.rs test fixture `with x as (select 1) select * from x`.
        "with x as (select 1) select * from x",
        // A representative CTE + subquery + JOIN shape a real analyst would type.
        "WITH recent AS (SELECT id, tahun FROM silver.orders_enriched WHERE tahun >= 2024) \
         SELECT r.id, c.email FROM recent r JOIN silver.customers c ON c.id = r.id \
         WHERE r.id IN (SELECT id FROM silver.flagged)",
    ];

    /// The exact classes the WS7 plan's Hard Requirement 1 (M1) requires
    /// a named test for. Each is checked for parse success here (once,
    /// recorded) — the `table_substitution` module (WS7 item B3) then
    /// proves table substitution masks/filters correctly for every one
    /// that DOES parse; one that does NOT parse is covered instead by
    /// the `refusals` module's `refuses_unparseable_shapes` (WS7 item B5).
    const M1_CLASS_SHAPES: &[(&str, &str)] = &[
        (
            "where_oracle",
            "SELECT count() FROM silver.customers WHERE email LIKE 'a%'",
        ),
        (
            "group_by_order_by",
            "SELECT email, count() FROM silver.customers GROUP BY email ORDER BY email",
        ),
        (
            "columns_dynamic_selector",
            "SELECT COLUMNS('e.*') FROM silver.customers",
        ),
        ("star_except", "SELECT * EXCEPT (id) FROM silver.customers"),
        ("qualified_star", "SELECT c.* FROM silver.customers c"),
        (
            "join_on_masked_column",
            "SELECT o.id FROM silver.orders_enriched o JOIN silver.customers c ON c.email = o.email",
        ),
        (
            "self_join",
            "SELECT a.id FROM silver.customers a JOIN silver.customers b ON a.email = b.email",
        ),
        (
            "cte_over_table",
            "WITH x AS (SELECT * FROM silver.customers) SELECT * FROM x",
        ),
        (
            "union_branch",
            "SELECT email FROM silver.customers UNION ALL SELECT email FROM silver.customers_archive",
        ),
        (
            "lambda_over_column",
            "SELECT arrayMap(x -> x, [email]) FROM silver.customers",
        ),
        (
            "array_join",
            "SELECT arr FROM silver.tags_table ARRAY JOIN tags AS arr",
        ),
        (
            "with_scalar_alias",
            "WITH 2024 AS target_year SELECT * FROM silver.customers WHERE tahun = target_year",
        ),
    ];

    #[test]
    fn clickhouse_dialect_parses_every_real_shape() {
        for sql in CLICKHOUSE_SHAPES {
            let result = Parser::parse_sql(&ClickHouseDialect {}, sql);
            assert!(result.is_ok(), "failed to parse: {sql}\n{result:?}");
        }
    }

    /// Not an assertion of pass/fail either way for the M1 classes —
    /// this test's OUTPUT is read by the implementer and used to fill
    /// in `super::REFUSED_UNPARSEABLE`'s entries per WS7 item B1 Step 3. It
    /// always passes; it exists to make the finding reproducible in CI
    /// forever, not just once during planning.
    #[test]
    fn record_m1_class_parse_results() {
        for (label, sql) in M1_CLASS_SHAPES {
            let result = Parser::parse_sql(&ClickHouseDialect {}, sql);
            eprintln!(
                "{label}: {sql} => {}",
                if result.is_ok() { "PARSES" } else { "REJECTED" }
            );
        }
    }

    #[test]
    fn generic_dialect_parses_a_representative_trino_shape() {
        // Trino catalog.schema.table qualification (WS2's engine) — no
        // PrestoDialect exists in sqlparser 0.62 (verified: the
        // `sqlparser::dialect` module's exported dialect list has no
        // Presto/Trino entry), so this is GenericDialect's job.
        let sql = "SELECT o.id, o.email FROM iceberg.serving.mart_orders o WHERE o.tahun = 2024";
        assert!(Parser::parse_sql(&GenericDialect {}, sql).is_ok());
    }
}

#[cfg(test)]
mod external_catalog_substitution {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::collections::HashMap;

    use sqlparser::dialect::{ClickHouseDialect, Dialect};
    use sqlparser::parser::Parser;

    use super::{
        Engine, PlaceholderValues, TableObligations, canonicalize_full, referenced_table_keys,
        substitute_governed_tables,
    };

    fn obligation(mask: &[&str], filter: Option<&str>, columns: &[&str]) -> TableObligations {
        TableObligations {
            mask: mask.iter().map(|c| (*c).to_owned()).collect(),
            row_filter: filter.map(str::to_owned),
            real_columns: Some(columns.iter().map(|c| (*c).to_owned()).collect()),
        }
    }

    fn rewrite(
        sql: &str,
        dialect: &dyn Dialect,
        engine: Engine,
        obligations: &HashMap<String, TableObligations>,
    ) -> String {
        let out = substitute_governed_tables(
            sql,
            dialect,
            engine,
            obligations,
            &PlaceholderValues::none(),
        )
        .unwrap_or_else(|err| panic!("rewrite failed ({err}): {sql}"));
        Parser::parse_sql(dialect, &out)
            .unwrap_or_else(|err| panic!("rewrite does not parse ({err}): {out}"));
        out
    }

    fn catalog_obligation() -> HashMap<String, TableObligations> {
        HashMap::from([(
            "erp_pg.public.customers".to_owned(),
            obligation(
                &["email"],
                Some("tenant_id = 'tenant-a'"),
                &["id", "email", "tenant_id"],
            ),
        )])
    }

    /// A policy authored on the full 3-part name binds to that catalog on
    /// `Trino` and keeps the whole identifier on the derived table's `FROM`.
    #[test]
    fn a_three_part_policy_masks_and_filters_its_trino_catalog() {
        let out = rewrite(
            "SELECT * FROM erp_pg.public.customers",
            &super::TrinoDialect::default(),
            Engine::Trino,
            &catalog_obligation(),
        );
        assert!(out.contains("\"erp_pg\".\"public\".\"customers\""), "{out}");
        assert!(
            out.contains("CASE WHEN \"email\" IS NULL THEN NULL ELSE '***' END AS \"email\""),
            "{out}"
        );
        assert!(out.contains("WHERE tenant_id = 'tenant-a'"), "{out}");
    }

    /// The same 3-part policy on `ClickHouse`, in that engine's dialect and
    /// with its own quote characters.
    #[test]
    fn a_three_part_policy_masks_and_filters_its_clickhouse_catalog() {
        let out = rewrite(
            "SELECT * FROM erp_pg.public.customers",
            &ClickHouseDialect {},
            Engine::ClickHouse,
            &catalog_obligation(),
        );
        assert!(out.contains("`erp_pg`.`public`.`customers`"), "{out}");
        assert!(
            out.contains("replaceRegexpOne(toString(`email`), '(?s)^.*$', '***') AS `email`"),
            "{out}"
        );
        assert!(out.contains("WHERE tenant_id = 'tenant-a'"), "{out}");
    }

    /// A catalog-scoped policy must not govern the same schema/table in a
    /// different catalog.
    #[test]
    fn a_three_part_policy_does_not_leak_onto_another_catalog() {
        for (dialect, engine) in [
            (&ClickHouseDialect {} as &dyn Dialect, Engine::ClickHouse),
            (
                &super::TrinoDialect::default() as &dyn Dialect,
                Engine::Trino,
            ),
        ] {
            let out = rewrite(
                "SELECT * FROM crm_pg.public.customers",
                dialect,
                engine,
                &catalog_obligation(),
            );
            assert!(!out.contains("***"), "{out}");
            assert!(!out.contains("tenant-a"), "{out}");
            assert!(!out.contains("FROM (SELECT"), "{out}");
        }
    }

    /// The historical behaviour: a two-part policy still governs a table
    /// reached through a catalog-qualified name, and the derived table
    /// keeps the full 3-part source.
    #[test]
    fn a_two_part_policy_still_applies_to_a_three_part_query() {
        let obligations = HashMap::from([(
            "public.customers".to_owned(),
            obligation(&["email"], Some("id <= 4"), &["id", "email"]),
        )]);
        for (dialect, engine) in [
            (&ClickHouseDialect {} as &dyn Dialect, Engine::ClickHouse),
            (
                &super::TrinoDialect::default() as &dyn Dialect,
                Engine::Trino,
            ),
        ] {
            let out = rewrite(
                "SELECT * FROM erp_pg.public.customers",
                dialect,
                engine,
                &obligations,
            );
            assert!(out.contains("***"), "{out}");
            assert!(out.contains("WHERE id <= 4"), "{out}");
        }
    }

    /// When both policies match, every mask applies and the row filters are
    /// AND-ed — no obligation is silently dropped.
    #[test]
    fn two_part_and_three_part_policies_merge_masks_and_row_filters() {
        let obligations = HashMap::from([
            (
                "public.customers".to_owned(),
                obligation(
                    &["phone"],
                    Some("region = 'east'"),
                    &["id", "email", "phone", "region", "tenant_id"],
                ),
            ),
            (
                "erp_pg.public.customers".to_owned(),
                obligation(
                    &["email"],
                    Some("tenant_id = 'tenant-a'"),
                    &["id", "email", "phone", "region", "tenant_id"],
                ),
            ),
        ]);
        let out = rewrite(
            "SELECT * FROM erp_pg.public.customers",
            &ClickHouseDialect {},
            Engine::ClickHouse,
            &obligations,
        );
        assert!(out.contains("`email`"), "{out}");
        assert!(out.contains("`phone`"), "{out}");
        assert!(out.contains(") AND ("), "{out}");
        assert!(out.contains("region = 'east'"), "{out}");
        assert!(out.contains("tenant_id = 'tenant-a'"), "{out}");

        // The other catalog sees only the two-part policy.
        let other = rewrite(
            "SELECT * FROM crm_pg.public.customers",
            &ClickHouseDialect {},
            Engine::ClickHouse,
            &obligations,
        );
        assert!(other.contains("region = 'east'"), "{other}");
        assert!(!other.contains("tenant-a"), "{other}");
    }

    #[test]
    fn a_three_part_authored_name_keeps_its_full_canonical_key() {
        let dialect = ClickHouseDialect {};
        let keys = referenced_table_keys("SELECT * FROM ERC_PG.Public.Customers", &dialect)
            .expect("parse");
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].short, "public.customers");
        assert_eq!(keys[0].full, "erc_pg.public.customers");
        assert_eq!(
            canonicalize_full(&[
                "ERC_PG".to_owned(),
                "Public".to_owned(),
                "Customers".to_owned()
            ]),
            "erc_pg.public.customers"
        );
    }

    #[test]
    fn unparseable_sql_over_a_three_part_external_table_fails_closed() {
        for (dialect, engine) in [
            (&ClickHouseDialect {} as &dyn Dialect, Engine::ClickHouse),
            (
                &super::TrinoDialect::default() as &dyn Dialect,
                Engine::Trino,
            ),
        ] {
            assert!(
                substitute_governed_tables(
                    "SELCT * FROM erp_pg.public.customers",
                    dialect,
                    engine,
                    &catalog_obligation(),
                    &PlaceholderValues::none(),
                )
                .is_err()
            );
        }
    }

    #[test]
    fn conflicting_real_columns_refuse_the_rewrite() {
        let obligations = HashMap::from([
            (
                "public.customers".to_owned(),
                obligation(&["email"], None, &["id", "email"]),
            ),
            (
                "erp_pg.public.customers".to_owned(),
                obligation(&["email"], None, &["id", "email", "phone"]),
            ),
        ]);
        assert!(
            substitute_governed_tables(
                "SELECT * FROM erp_pg.public.customers",
                &ClickHouseDialect {},
                Engine::ClickHouse,
                &obligations,
                &PlaceholderValues::none(),
            )
            .is_err()
        );
    }
}
