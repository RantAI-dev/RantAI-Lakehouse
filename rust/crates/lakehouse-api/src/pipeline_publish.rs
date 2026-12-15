//! `BLD-17` P9, P11 and P13/D6: deciding whether a staged table may be
//! published, and the fixed sentences a refusal carries.
//!
//! A pipeline's run writes each table through `__staging_<table>` first
//! (`dagster/dispar_orchestrate/incremental_write.py`), so the staging table
//! is the one point where the new rows can be compared with the live ones and
//! checked against the quality rules while readers still see the old table.
//! This module holds the pure half of that decision: the column comparison and
//! the text. [`crate::routes::pipeline_publish`] (S1-T7) reads the columns
//! from `ClickHouse` and asks the quality gate (S1-T6).
//!
//! Every sentence is built from fixed text plus the customer's own stored
//! metadata (the table, the rule's name, its threshold) — never from an
//! engine's error text (AGENTS.md principle 4).
//!
//! # `onColumnChange` (P9)
//!
//! | choice | added | removed | retyped |
//! | --- | --- | --- | --- |
//! | `fail` (Stop the run) | stops | stops | stops |
//! | `add` (Allow new columns) | fine | stops | stops |
//! | `replace` (Take the new columns) | fine | fine | fine |
//!
//! Columns are compared as sets by name; a type is the exact
//! `system.columns.type` string. Order alone is never a change. A table with
//! no live rows/columns (its first run) never stops.

use std::collections::BTreeMap;

use lakehouse_store::pipelines::OnColumnChange;

/// The prefix every writer stages a table under before making its rows live.
///
/// Mirrors `incremental_write._staging_name` in
/// `dagster/dispar_orchestrate/incremental_write.py`, which builds
/// `__staging_<table>` the same way. A test on each side pins the text
/// (`the_staging_prefix_is_the_orchestrators` here,
/// `test_the_staging_prefix_is_the_apis` there), so a change on one side
/// cannot silently stop the API from finding the table the writer staged.
pub const STAGING_PREFIX: &str = "__staging_";

/// D5: the run did not stage the table this pipeline writes — the writer and
/// the API disagree about the definition, so nothing is published (fail
/// closed).
pub const STAGING_MISSING: &str = "the new rows were not found; nothing was published";

/// D5: a `staged` list that is not exactly the tables this pipeline writes.
pub const STAGED_MISMATCH: &str =
    "the tables the run staged are not the tables this pipeline writes; nothing was published";

/// At most this many names appear in one D6 sentence; the rest become
/// `and N more` so a table with 40 columns cannot produce a paragraph.
const MAX_NAMES: usize = 10;

/// P9: how a staged table differs from the live one, by column name.
///
/// Empty lists mean "no difference of that kind"; [`column_change`] returns
/// `None` rather than an all-empty value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnChange {
    /// Live columns the new rows no longer have, sorted by name.
    pub removed: Vec<String>,
    /// New columns the live table does not have, sorted by name.
    pub added: Vec<String>,
    /// Columns present in both with a different `system.columns.type`,
    /// sorted by name.
    pub retyped: Vec<String>,
}

impl ColumnChange {
    /// Whether any kind of difference was found.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.removed.is_empty() && self.added.is_empty() && self.retyped.is_empty()
    }
}

/// P9: whether `mode` stops this run from publishing the table, and what
/// changed when it does.
///
/// `live` is the live table's `(name, type)` columns and `new` the staged
/// table's. `live` empty is the table's first run, which never stops (there
/// is nothing to break); `Replace` never stops. `Add` stops only on a removed
/// or retyped column; `Fail` stops on any difference. Order is ignored, and a
/// type is compared as the exact `system.columns.type` string.
///
/// Unit tests cover every row of the table in the module docs; the route
/// passes [`OnColumnChange::parse`]ed stored choices only.
#[must_use]
pub fn column_change(
    live: &[(String, String)],
    new: &[(String, String)],
    mode: OnColumnChange,
) -> Option<ColumnChange> {
    if live.is_empty() || mode == OnColumnChange::Replace {
        return None;
    }
    let live: BTreeMap<&str, &str> = live
        .iter()
        .map(|(name, kind)| (name.as_str(), kind.as_str()))
        .collect();
    let new: BTreeMap<&str, &str> = new
        .iter()
        .map(|(name, kind)| (name.as_str(), kind.as_str()))
        .collect();
    let mut change = ColumnChange {
        removed: live
            .keys()
            .filter(|name| !new.contains_key(*name))
            .map(|name| (*name).to_owned())
            .collect(),
        added: new
            .keys()
            .filter(|name| !live.contains_key(*name))
            .map(|name| (*name).to_owned())
            .collect(),
        retyped: new
            .iter()
            .filter(|(name, kind)| live.get(*name).is_some_and(|live_kind| live_kind != *kind))
            .map(|(name, _)| (*name).to_owned())
            .collect(),
    };
    if change.is_empty()
        || (mode == OnColumnChange::Add && change.removed.is_empty() && change.retyped.is_empty())
    {
        return None;
    }
    change.removed.sort();
    change.added.sort();
    change.retyped.sort();
    Some(change)
}

/// A name list cut at [`MAX_NAMES`], then `and N more` — D6's shape.
fn name_list(names: &[String]) -> String {
    let shown = names
        .iter()
        .take(MAX_NAMES)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    match names.len().checked_sub(MAX_NAMES) {
        Some(rest) if rest > 0 => format!("{shown} and {rest} more"),
        _ => shown,
    }
}

/// D6: `"{zone}.{table} was not published: columns changed ({detail}). …"`.
///
/// `detail` is `removed: …`, `added: …` and `type changed: …`, in that order,
/// joined by `; `.
#[must_use]
pub fn not_published_columns(zone: &str, table: &str, change: &ColumnChange) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(3);
    if !change.removed.is_empty() {
        parts.push(format!("removed: {}", name_list(&change.removed)));
    }
    if !change.added.is_empty() {
        parts.push(format!("added: {}", name_list(&change.added)));
    }
    if !change.retyped.is_empty() {
        parts.push(format!("type changed: {}", name_list(&change.retyped)));
    }
    format!(
        "{zone}.{table} was not published: columns changed ({}). It keeps its last version. \
         Change the steps, or allow the change under Output.",
        parts.join("; ")
    )
}

/// D6: `"{zone}.{table} was not published: quality rule \"{rule}\" failed …"`.
#[must_use]
pub fn not_published_rule(
    zone: &str,
    table: &str,
    rule: &str,
    value: &str,
    threshold: &str,
) -> String {
    format!(
        "{zone}.{table} was not published: quality rule \"{rule}\" failed ({value}; expected \
         {threshold}). It keeps its last version."
    )
}

/// D6: `"{zone}.{table} was not published: quality rule \"{rule}\" could not be
/// checked against the new rows. …"` — P12's fail-closed answer for a blocking
/// rule the evaluator cannot run.
#[must_use]
pub fn not_published_unchecked(zone: &str, table: &str, rule: &str) -> String {
    format!(
        "{zone}.{table} was not published: quality rule \"{rule}\" could not be checked against \
         the new rows. It keeps its last version."
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::{
        ColumnChange, STAGING_PREFIX, column_change, not_published_columns, not_published_rule,
        not_published_unchecked,
    };
    use lakehouse_store::pipelines::OnColumnChange;

    fn columns(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, kind)| ((*name).to_owned(), (*kind).to_owned()))
            .collect()
    }

    /// P9: a table with no live columns is on its first run — there is
    /// nothing to break, whatever the steps return.
    #[test]
    fn a_first_run_publishes_whatever_its_columns() {
        let new = columns(&[("id", "UInt64"), ("total", "Float64")]);
        for mode in [
            OnColumnChange::Fail,
            OnColumnChange::Add,
            OnColumnChange::Replace,
        ] {
            assert_eq!(
                column_change(&[], &new, mode),
                None,
                "{mode:?} must not stop a first run"
            );
        }
    }

    /// `replace` is the behaviour before BLD-17: the table takes whatever the
    /// last step returns.
    #[test]
    fn take_the_new_columns_publishes_a_removed_column() {
        let live = columns(&[("id", "UInt64"), ("total", "Float64")]);
        let new = columns(&[("id", "UInt64")]);
        assert_eq!(column_change(&live, &new, OnColumnChange::Replace), None);
    }

    #[test]
    fn allow_new_columns_publishes_an_added_column() {
        let live = columns(&[("id", "UInt64")]);
        let new = columns(&[("id", "UInt64"), ("total", "Float64")]);
        assert_eq!(column_change(&live, &new, OnColumnChange::Add), None);
    }

    #[test]
    fn allow_new_columns_stops_a_removed_column() {
        let live = columns(&[("id", "UInt64"), ("total", "Float64")]);
        let new = columns(&[("id", "UInt64")]);
        let change = column_change(&live, &new, OnColumnChange::Add)
            .expect("a removed column stops the run");
        assert_eq!(change.removed, vec!["total".to_owned()]);
        assert_eq!(change.added, Vec::<String>::new());
        assert_eq!(change.retyped, Vec::<String>::new());
    }

    #[test]
    fn allow_new_columns_stops_a_retyped_column() {
        let live = columns(&[("id", "UInt64"), ("total", "Float64")]);
        let new = columns(&[("id", "UInt64"), ("total", "String")]);
        let change = column_change(&live, &new, OnColumnChange::Add)
            .expect("a retyped column stops the run");
        assert_eq!(change.retyped, vec!["total".to_owned()]);
        assert_eq!(change.removed, Vec::<String>::new());
        assert_eq!(change.added, Vec::<String>::new());
    }

    #[test]
    fn stop_the_run_stops_an_added_column() {
        let live = columns(&[("id", "UInt64")]);
        let new = columns(&[("id", "UInt64"), ("total", "Float64")]);
        let change = column_change(&live, &new, OnColumnChange::Fail)
            .expect("an added column stops the run");
        assert_eq!(change.added, vec!["total".to_owned()]);
    }

    /// P9: "Compared by name and exact type; order is ignored."
    #[test]
    fn column_order_alone_is_not_a_change() {
        let live = columns(&[("id", "UInt64"), ("total", "Float64")]);
        let new = columns(&[("total", "Float64"), ("id", "UInt64")]);
        for mode in [OnColumnChange::Fail, OnColumnChange::Add] {
            assert_eq!(column_change(&live, &new, mode), None, "{mode:?}");
        }
    }

    /// D6: at most ten names, then `and N more`.
    #[test]
    fn the_sentence_lists_ten_names_and_counts_the_rest() {
        let removed: Vec<String> = (0..12).map(|n| format!("col_{n:02}")).collect();
        let change = ColumnChange {
            removed,
            added: Vec::new(),
            retyped: Vec::new(),
        };
        let sentence = not_published_columns("silver", "orders", &change);
        assert_eq!(
            sentence,
            "silver.orders was not published: columns changed (removed: col_00, col_01, col_02, \
             col_03, col_04, col_05, col_06, col_07, col_08, col_09 and 2 more). It keeps its last \
             version. Change the steps, or allow the change under Output."
        );
        // The other two sentences are D6's text verbatim.
        assert_eq!(
            not_published_rule("silver", "orders", "rows_filled", "3", ">= 10"),
            "silver.orders was not published: quality rule \"rows_filled\" failed (3; expected \
             >= 10). It keeps its last version."
        );
        assert_eq!(
            not_published_unchecked("silver", "orders", "rows_filled"),
            "silver.orders was not published: quality rule \"rows_filled\" could not be checked \
             against the new rows. It keeps its last version."
        );
    }

    /// The prefix is a contract with the writer; its own test
    /// (`test_the_staging_prefix_is_the_apis`) pins the other side.
    #[test]
    fn the_staging_prefix_is_the_orchestrators() {
        assert_eq!(STAGING_PREFIX, "__staging_");
    }
}
