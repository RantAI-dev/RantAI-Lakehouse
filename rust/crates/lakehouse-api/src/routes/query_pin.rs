//! `DATA-85`: a query pinned to a table version that is gone says so.
//!
//! A raw table is read at a past version with `SETTINGS iceberg_snapshot_id =
//! <id>` on `ClickHouse` and `FOR VERSION AS OF <id>` on `Trino`. Versions
//! expire (seven days by default), so a saved query with an old pin ends up
//! asking for a version the table no longer has. The engine refuses it, but
//! its answer is either a code this API does not name (`ClickHouse`) or has
//! no code at all (`Trino`: `lakehouse-trino` keeps the message and drops the
//! error name), so the person used to read the default "The engine could not
//! run this statement." and had no way to know why.
//!
//! This module settles the one cause that can be settled without guessing: it
//! reads the pins from the parsed statement and asks the Iceberg catalog
//! whether the table has the version. A version the catalog does not list is a
//! fact, the same one for both engines. The engine's text is never read for a
//! cause (`AGENTS.md` principle 2) and never reaches a response (principle 4).
//!
//! What it does when it is not sure: nothing. A catalog that is down, slow or
//! without the table leaves the default sentence, never a guess and never a
//! different error (`DATA-85` D6).

use std::convert::Infallible;
use std::ops::ControlFlow;
use std::time::Duration;

use iceberg::TableIdent;
use lakehouse_iceberg::rest;
use sqlparser::ast::{
    Expr, Query, TableFactor, TableVersion, Value, ValueWithSpan, Visit, Visitor,
};
use sqlparser::dialect::ClickHouseDialect;
use sqlparser::parser::Parser;

use super::query::{ALLOWED_SETTING, raw_table_name};
use crate::lakehouse_catalog;
use crate::sql_rewrite::{TrinoDialect, canonical_object_name, normalize_past_version_clause};
use crate::state::AppState;

/// One limit for the whole check, however many tables are pinned (`DATA-85`
/// D6). The run has already failed; the answer is not worth a longer wait.
const CHECK_BUDGET: Duration = Duration::from_secs(5);

/// The version a statement names for a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PinnedVersion {
    /// A plain number that fits a snapshot id (`i64`).
    Id(i64),
    /// Digits that do not fit `i64`: no table can have this version
    /// (`DATA-85` D5), so the catalog is not asked.
    OutOfRange,
}

/// A raw table and the version the statement pins it to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Pin {
    /// The canonical name, `bronze.<table>` (see `raw_table_name`).
    pub table: String,
    pub version: PinnedVersion,
}

/// The version `expr` names, when it is a plain number: only digits, as
/// `DATA-21` D2 accepts a version id. A string, a negative number, a
/// fraction or an expression is no pin here, so the failure keeps the message
/// it had (`DATA-85` D5).
fn plain_version(expr: &Expr) -> Option<PinnedVersion> {
    let Expr::Value(ValueWithSpan {
        value: Value::Number(text, false),
        ..
    }) = expr
    else {
        return None;
    };
    if text.is_empty() || !text.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(
        text.parse::<i64>()
            .map_or(PinnedVersion::OutOfRange, PinnedVersion::Id),
    )
}

/// The pins in `sql`, the statement the engine ran, read from its parse with
/// the dialect the engine uses, never by searching the text: the same words in
/// a string literal or a comment are no pin (`DATA-85` D5).
///
/// `ClickHouse` pins the whole statement, so every raw table it reads is
/// paired with every `iceberg_snapshot_id` any of its `SETTINGS` clauses
/// names. `Trino` pins a table where it is written: each
/// `FOR VERSION AS OF <id>` belongs to its own table only. Only raw tables
/// (`bronze.<name>`) are listed; a statement that does not parse has none.
pub(crate) fn pins_in(sql: &str, trino: bool) -> Vec<Pin> {
    if trino {
        trino_pins(sql)
    } else {
        clickhouse_pins(sql)
    }
}

/// Every `iceberg_snapshot_id` of a `SETTINGS` clause on a query, subqueries
/// and CTEs included (`SettingsFinder` in `query.rs` reaches the same nodes
/// to refuse any other setting). A table function's own settings and an
/// `INSERT`'s are not a version of the statement's reads.
struct SnapshotSettings {
    found: Vec<PinnedVersion>,
}

impl Visitor for SnapshotSettings {
    type Break = Infallible;

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<Infallible> {
        for setting in query.settings.iter().flatten() {
            if setting.key.value == ALLOWED_SETTING
                && let Some(version) = plain_version(&setting.value)
            {
                self.found.push(version);
            }
        }
        ControlFlow::Continue(())
    }
}

fn clickhouse_pins(sql: &str) -> Vec<Pin> {
    let dialect = ClickHouseDialect {};
    let Ok(statements) = Parser::parse_sql(&dialect, sql) else {
        return Vec::new();
    };
    let mut settings = SnapshotSettings { found: Vec::new() };
    let _: ControlFlow<Infallible> = statements.visit(&mut settings);
    if settings.found.is_empty() {
        return Vec::new();
    }
    let mut tables: Vec<String> = crate::sql_rewrite::referenced_tables(sql, &dialect)
        .unwrap_or_default()
        .into_iter()
        .filter(|table| raw_table_name(table).is_some())
        .collect();
    tables.sort();
    tables.dedup();
    let mut pins = Vec::new();
    for table in &tables {
        for version in &settings.found {
            pins.push(Pin {
                table: table.clone(),
                version: *version,
            });
        }
    }
    pins
}

/// Every `VERSION AS OF <id>` on a raw table, with the table it is written on.
struct TableVersions {
    found: Vec<Pin>,
}

impl Visitor for TableVersions {
    type Break = Infallible;

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<Infallible> {
        if let TableFactor::Table {
            name,
            args: None,
            version: Some(TableVersion::VersionAsOf(expr)),
            ..
        } = factor
            && let Some(version) = plain_version(expr)
        {
            let table = canonical_object_name(name);
            if raw_table_name(&table).is_some() {
                self.found.push(Pin { table, version });
            }
        }
        ControlFlow::Continue(())
    }
}

fn trino_pins(sql: &str) -> Vec<Pin> {
    // `Trino` writes `FOR VERSION AS OF <id>`; `sqlparser` reads
    // `VERSION AS OF <id>` (`DATA-21` D2), as the rest of this crate does.
    let Ok(normalized) = normalize_past_version_clause(sql) else {
        return Vec::new();
    };
    let Ok(statements) = Parser::parse_sql(&TrinoDialect::default(), &normalized) else {
        return Vec::new();
    };
    let mut versions = TableVersions { found: Vec::new() };
    let _: ControlFlow<Infallible> = statements.visit(&mut versions);
    versions.found
}

/// Whether the catalog shows that at least one of `pins` names a version its
/// table does not have (`DATA-85` D1).
///
/// `false` means "not shown", which includes every case this could not find
/// out: the catalog is down or slow (one limit of [`CHECK_BUDGET`] for the
/// whole check), the table is not there, or the table could not be loaded.
/// The caller then keeps the default sentence (`DATA-85` D6); the reason is
/// logged as a warning, with no engine text.
pub(crate) async fn any_version_missing(state: &AppState, pins: &[Pin]) -> bool {
    match tokio::time::timeout(CHECK_BUDGET, check_pins(state, pins)).await {
        Ok(missing) => missing,
        Err(_elapsed) => {
            tracing::warn!(
                "DATA-85: the table version check timed out; the default sentence stays"
            );
            false
        }
    }
}

async fn check_pins(state: &AppState, pins: &[Pin]) -> bool {
    // No table has an id that does not fit 64 bits; nothing to load.
    if pins
        .iter()
        .any(|pin| pin.version == PinnedVersion::OutOfRange)
    {
        return true;
    }
    let mut tables: Vec<&str> = pins.iter().map(|pin| pin.table.as_str()).collect();
    tables.sort_unstable();
    tables.dedup();
    for table in tables {
        let Some(held) = snapshot_ids(state, table).await else {
            continue;
        };
        let lacks = pins
            .iter()
            .filter(|pin| pin.table == table)
            .any(|pin| matches!(pin.version, PinnedVersion::Id(id) if !held.contains(&id)));
        if lacks {
            return true;
        }
    }
    false
}

/// The snapshot ids the catalog lists for the raw table `table`
/// (`bronze.<name>`), or `None` when they could not be read. It reads the
/// table's metadata only, no manifests (`rest::load_table_detail`).
async fn snapshot_ids(state: &AppState, table: &str) -> Option<Vec<i64>> {
    let name = raw_table_name(table)?;
    let ident = TableIdent::new(
        lakehouse_iceberg::bronze::bronze_namespace().ok()?,
        name.to_owned(),
    );
    let detail = lakehouse_catalog::call(state, move |client| {
        let ident = ident.clone();
        async move { rest::load_table_detail(&client, &ident).await }
    })
    .await;
    match detail {
        Ok(detail) => Some(
            detail
                .snapshots
                .iter()
                .map(|snapshot| snapshot.id)
                .collect(),
        ),
        Err(err) => {
            tracing::warn!(
                ?err,
                table,
                "DATA-85: the table version check could not load the table; \
                 the default sentence stays"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pin(table: &str, version: i64) -> Pin {
        Pin {
            table: table.to_owned(),
            version: PinnedVersion::Id(version),
        }
    }

    #[test]
    fn a_clickhouse_statement_pins_every_raw_table_it_reads() {
        let pins = pins_in(
            "SELECT * FROM bronze.orders SETTINGS iceberg_snapshot_id = 5",
            false,
        );
        assert_eq!(pins, vec![pin("bronze.orders", 5)]);
    }

    #[test]
    fn a_clickhouse_pin_reads_through_the_iceberg_database_name() {
        let pins = pins_in(
            "SELECT * FROM icecat_api.`bronze.orders` SETTINGS iceberg_snapshot_id = 5",
            false,
        );
        assert_eq!(pins, vec![pin("bronze.orders", 5)]);
    }

    #[test]
    fn a_clickhouse_pin_in_a_subquery_and_in_a_cte_is_found() {
        let in_subquery = pins_in(
            "SELECT * FROM (SELECT * FROM bronze.orders SETTINGS iceberg_snapshot_id = 7) AS s",
            false,
        );
        assert_eq!(in_subquery, vec![pin("bronze.orders", 7)]);
        let in_cte = pins_in(
            "WITH x AS (SELECT * FROM bronze.orders SETTINGS iceberg_snapshot_id = 8) \
             SELECT * FROM x",
            false,
        );
        assert_eq!(in_cte, vec![pin("bronze.orders", 8)]);
    }

    #[test]
    fn a_clickhouse_pin_applies_to_both_raw_tables_of_a_join_and_skips_the_others() {
        let pins = pins_in(
            "SELECT * FROM bronze.orders AS o JOIN bronze.items AS i ON o.id = i.order_id \
             JOIN serving.mart_x AS m ON m.id = o.id SETTINGS iceberg_snapshot_id = 3",
            false,
        );
        assert_eq!(pins, vec![pin("bronze.items", 3), pin("bronze.orders", 3)]);
    }

    #[test]
    fn a_pin_written_only_in_a_string_literal_or_a_comment_is_no_pin() {
        for sql in [
            "SELECT 'SETTINGS iceberg_snapshot_id = 5' FROM bronze.orders",
            "SELECT * FROM bronze.orders -- SETTINGS iceberg_snapshot_id = 5",
            "SELECT * FROM bronze.orders /* SETTINGS iceberg_snapshot_id = 5 */",
        ] {
            assert_eq!(pins_in(sql, false), Vec::<Pin>::new(), "{sql}");
        }
        for sql in [
            "SELECT 'FOR VERSION AS OF 5' FROM bronze.orders",
            "SELECT * FROM bronze.orders -- FOR VERSION AS OF 5",
            "SELECT * FROM bronze.orders /* FOR VERSION AS OF 5 */",
        ] {
            assert_eq!(pins_in(sql, true), Vec::<Pin>::new(), "{sql}");
        }
    }

    #[test]
    fn a_statement_with_no_pin_has_no_pins_on_either_engine() {
        assert_eq!(
            pins_in("SELECT * FROM bronze.orders", false),
            Vec::<Pin>::new()
        );
        assert_eq!(
            pins_in("SELECT * FROM iceberg.bronze.orders", true),
            Vec::<Pin>::new()
        );
        assert_eq!(pins_in("not sql at all (", false), Vec::<Pin>::new());
        assert_eq!(pins_in("not sql at all (", true), Vec::<Pin>::new());
    }

    #[test]
    fn a_trino_pin_belongs_to_the_table_it_is_written_on() {
        let pins = pins_in(
            "SELECT * FROM iceberg.bronze.orders FOR VERSION AS OF 11 AS o \
             JOIN iceberg.bronze.items FOR VERSION AS OF 12 AS i ON o.id = i.order_id \
             JOIN iceberg.bronze.parts AS p ON p.id = o.id",
            true,
        );
        assert_eq!(
            pins,
            vec![pin("bronze.orders", 11), pin("bronze.items", 12)]
        );
    }

    #[test]
    fn a_trino_pin_in_a_subquery_and_in_a_cte_is_found() {
        let in_subquery = pins_in(
            "SELECT * FROM (SELECT * FROM iceberg.bronze.orders FOR VERSION AS OF 21) AS s",
            true,
        );
        assert_eq!(in_subquery, vec![pin("bronze.orders", 21)]);
        let in_cte = pins_in(
            "WITH x AS (SELECT * FROM iceberg.bronze.orders FOR VERSION AS OF 22) \
             SELECT * FROM x",
            true,
        );
        assert_eq!(in_cte, vec![pin("bronze.orders", 22)]);
    }

    #[test]
    fn a_pin_on_a_table_that_is_not_raw_is_not_listed() {
        assert_eq!(
            pins_in(
                "SELECT * FROM iceberg.serving.mart_x FOR VERSION AS OF 5",
                true
            ),
            Vec::<Pin>::new()
        );
        assert_eq!(
            pins_in(
                "SELECT * FROM serving.mart_x SETTINGS iceberg_snapshot_id = 5",
                false
            ),
            Vec::<Pin>::new()
        );
    }

    #[test]
    fn an_id_over_sixty_four_bits_is_out_of_range_and_zero_is_an_id() {
        let huge = pins_in(
            "SELECT * FROM bronze.orders SETTINGS iceberg_snapshot_id = 99999999999999999999",
            false,
        );
        assert_eq!(
            huge,
            vec![Pin {
                table: "bronze.orders".to_owned(),
                version: PinnedVersion::OutOfRange,
            }]
        );
        let zero = pins_in(
            "SELECT * FROM iceberg.bronze.orders FOR VERSION AS OF 0",
            true,
        );
        assert_eq!(zero, vec![pin("bronze.orders", 0)]);
    }

    #[test]
    fn an_id_that_is_not_a_plain_number_is_no_pin() {
        for sql in [
            "SELECT * FROM bronze.orders SETTINGS iceberg_snapshot_id = '5'",
            "SELECT * FROM bronze.orders SETTINGS iceberg_snapshot_id = -5",
            "SELECT * FROM bronze.orders SETTINGS iceberg_snapshot_id = 5.5",
            "SELECT * FROM bronze.orders SETTINGS iceberg_snapshot_id = 1 + 1",
        ] {
            assert_eq!(pins_in(sql, false), Vec::<Pin>::new(), "{sql}");
        }
    }
}
