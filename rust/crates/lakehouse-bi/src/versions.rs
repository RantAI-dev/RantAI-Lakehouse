//! Version history of a dashboard (`BI-18` part C, part 2; decision "Version
//! history" in `docs/superpowers/plans/2026-10-14-bi-18c-layout.md`).
//!
//! # What a version is
//!
//! `console.bi_board_version` holds, per dashboard, a numbered snapshot of the
//! dashboard's CONTENT as JSON ([`BoardState`]): name, description, layout,
//! filters, refresh, grain, parameter controls, tabs, phone layout, and the
//! definition of every chart on it. It deliberately holds nothing about
//! sharing (public link, signed embeds, framing sites), the folder, the owner
//! or the author: going back must never re-open a link that was turned off or
//! move a dashboard. The author recorded is whoever made the change.
//!
//! A version is written once per request that changed the content, after the
//! change succeeded ([`record`]); a change that leaves the content as it was
//! writes none. The last [`KEEP`] are kept: older ones are tombstoned in the
//! same versioned-insert shape as every `console.bi_*` table (no mutation).
//! A dashboard removed from the trash for good takes its history with it
//! ([`remove_history`]).
//!
//! # Going back
//!
//! The API route re-checks the stored state against today's rules before it
//! writes anything (a column or metric that no longer exists makes the whole
//! revert fail with a plain sentence) and then writes the state back as a NEW
//! version, labelled "Restored v<n>" ([`record`]'s `label`), so going back is
//! itself undoable. Every chart the version had comes back: one deleted since is
//! taken out of the trash (`BI-18` part C review fix (BLOCKER) R7, which
//! withdrew the first decision that it would not); one removed from the trash
//! for good cannot, and the revert names it and leaves its tile out. Charts
//! added since move to the trash.

use std::collections::HashSet;

use lakehouse_clickhouse::{ChClient, ChError};
use lakehouse_core::ident::SqlLiteral;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::access::Viewer;
use crate::filters::FilterDef;
use crate::layout::{PhoneTile, Tab};
use crate::params::BoardParam;
use crate::store::{DEFAULT_BOARD_ID, LayoutMap, ensure_bi_table};

/// Versions kept per dashboard.
pub const KEEP: usize = 15;

/// Label prefix of a version the assistant's board write made (`AI-21`). The
/// author of such a version is the signed-in person, as for every change; the
/// label is what tells the assistant's change from the person's own.
pub const ASSISTANT_MARK: &str = "Assistant: ";

/// Label prefix of the version an assistant undo writes, followed by the number
/// of the version it undid (`Assistant undo of v6`).
pub const ASSISTANT_UNDO_PREFIX: &str = "Assistant undo of v";

/// Who made a change, as the history shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Author {
    /// Principal id, for the record; never shown.
    pub id: String,
    /// Display name, shown in the history.
    pub name: String,
}

/// One chart as a version holds it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StateChart {
    /// Chart id.
    pub id: String,
    /// Title, for messages.
    pub title: String,
    /// `ui` or `ai`, as `bi_chart.created_by`.
    pub created_by: String,
    /// The stored `spec_json` document: `{ spec, def, hasYear }`.
    pub spec: Value,
}

/// The content of a dashboard at one moment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoardState {
    /// Format of this document, for a later reader.
    pub v: u32,
    /// Display name.
    pub name: String,
    /// One-line purpose.
    #[serde(default)]
    pub description: String,
    /// Tile layout.
    #[serde(default)]
    pub layout: LayoutMap,
    /// Dashboard filters.
    #[serde(default)]
    pub filters: Vec<FilterDef>,
    /// Saved auto-refresh in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_seconds: Option<u32>,
    /// Saved grain.
    #[serde(default)]
    pub grain: String,
    /// Shown parameters with their saved values.
    #[serde(default)]
    pub params: Vec<BoardParam>,
    /// Tabs.
    #[serde(default)]
    pub tabs: Vec<Tab>,
    /// Phone layout.
    #[serde(default)]
    pub phone_layout: Vec<PhoneTile>,
    /// Saved theme, `""` for the console's (`BI-17` part A). Left out of the
    /// stored document when empty, so a version of a dashboard that never had
    /// one reads and writes as before.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub theme: String,
    /// Saved font, `""` for the console's own.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub font: String,
    /// Every chart on the dashboard.
    #[serde(default)]
    pub charts: Vec<StateChart>,
}

/// One row of the history, without the state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionEntry {
    /// Version number, 1 for the first.
    pub version: u32,
    /// Display name of whoever made the change.
    pub author: String,
    /// When, `ClickHouse`-formatted.
    pub at: String,
    /// What changed against the version before it, in a few words, or the label
    /// the version was written with ("Restored v2" for a revert).
    pub summary: String,
    /// Charts on the dashboard in this version.
    pub charts: usize,
}

fn row_str<'a>(row: &'a serde_json::Map<String, Value>, key: &str) -> &'a str {
    row.get(key).and_then(Value::as_str).unwrap_or("")
}

fn row_u32(row: &serde_json::Map<String, Value>, key: &str) -> u32 {
    row.get(key)
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0)
}

/// Read the current content of dashboard `id`: `None` when it is not live.
/// The built-in board is read as "Main" with whatever layout it has saved.
///
/// # Errors
///
/// Returns [`ChError`] on a `ClickHouse` failure.
pub async fn capture(ch: &ChClient, id: &str) -> Result<Option<BoardState>, ChError> {
    ensure_bi_table(ch).await?;
    let system = Viewer::system();
    let board = crate::store::get_board(ch, id, &system).await?;
    let (name, board) = match board {
        Some(b) => (b.name.clone(), Some(b)),
        None if id == DEFAULT_BOARD_ID => ("Main".to_owned(), None),
        None => return Ok(None),
    };
    let rows = ch
        .rows(
            &format!(
                "SELECT id, title, spec_json, created_by FROM console.bi_chart FINAL \
                 WHERE is_deleted = 0 AND (board = {id_lit}{blank}) ORDER BY created_at",
                id_lit = SqlLiteral::from(id),
                blank = if id == DEFAULT_BOARD_ID {
                    " OR board = ''"
                } else {
                    ""
                },
            ),
            None,
        )
        .await?;
    let charts = rows
        .iter()
        .filter_map(|r| {
            let spec: Value = serde_json::from_str(row_str(r, "spec_json")).ok()?;
            Some(StateChart {
                id: row_str(r, "id").to_owned(),
                title: row_str(r, "title").to_owned(),
                created_by: row_str(r, "created_by").to_owned(),
                spec,
            })
        })
        .collect();
    let b = board.as_ref();
    Ok(Some(BoardState {
        v: 1,
        name,
        description: b.and_then(|b| b.description.clone()).unwrap_or_default(),
        layout: b.and_then(|b| b.layout.clone()).unwrap_or_default(),
        filters: b.and_then(|b| b.filters.clone()).unwrap_or_default(),
        refresh_seconds: b.and_then(|b| b.refresh_seconds),
        grain: b.and_then(|b| b.grain.clone()).unwrap_or_default(),
        params: b.and_then(|b| b.params.clone()).unwrap_or_default(),
        tabs: b.and_then(|b| b.tabs.clone()).unwrap_or_default(),
        phone_layout: b.and_then(|b| b.phone_layout.clone()).unwrap_or_default(),
        theme: b.and_then(|b| b.theme.clone()).unwrap_or_default(),
        font: b.and_then(|b| b.font.clone()).unwrap_or_default(),
        charts,
    }))
}

/// Write a version of dashboard `id` if its content differs from the last one.
/// `label` names it when the change is not best described by what differs (a
/// revert is "Restored v2", `BI-18` part C review fix (SHOULD-FIX) R8).
/// Returns the new number, `None` when nothing changed or the board is not
/// live. Call it once per request, after the change succeeded.
///
/// # Errors
///
/// Returns [`ChError`] on a `ClickHouse` failure (the caller logs it: a
/// history write that fails must not fail the change that already happened).
pub async fn record(
    ch: &ChClient,
    id: &str,
    author: &Author,
    label: Option<&str>,
) -> Result<Option<u32>, ChError> {
    write(ch, id, author, Labelling::Given(label)).await
}

/// [`record`] for a change the assistant's board tools made (`AI-21`). The
/// author is still the signed-in person, so the label is what marks it: the
/// version is labelled [`ASSISTANT_MARK`] and what changed against the one
/// before it.
///
/// # Errors
///
/// Returns [`ChError`] on a `ClickHouse` failure.
pub async fn record_by_assistant(
    ch: &ChClient,
    id: &str,
    author: &Author,
) -> Result<Option<u32>, ChError> {
    write(ch, id, author, Labelling::Assistant).await
}

/// How [`write`] labels the version it writes.
enum Labelling<'a> {
    Given(Option<&'a str>),
    Assistant,
}

async fn write(
    ch: &ChClient,
    id: &str,
    author: &Author,
    labelling: Labelling<'_>,
) -> Result<Option<u32>, ChError> {
    // The built-in dashboard is code plus a saved layout; it keeps no history.
    if id == DEFAULT_BOARD_ID {
        return Ok(None);
    }
    let Some(state) = capture(ch, id).await? else {
        return Ok(None);
    };
    let json = serde_json::to_string(&state).unwrap_or_else(|_| "{}".to_owned());
    let last = ch
        .rows(
            &format!(
                "SELECT version, state_json FROM console.bi_board_version FINAL \
                 WHERE board = {} AND is_deleted = 0 ORDER BY version DESC LIMIT 1",
                SqlLiteral::from(id)
            ),
            None,
        )
        .await?;
    if last
        .first()
        .is_some_and(|r| row_str(r, "state_json") == json)
    {
        return Ok(None);
    }
    let label = match labelling {
        Labelling::Given(label) => label.unwrap_or("").to_owned(),
        Labelling::Assistant => {
            let before: Option<BoardState> = last
                .first()
                .and_then(|r| serde_json::from_str(row_str(r, "state_json")).ok());
            format!(
                "{ASSISTANT_MARK}{}",
                describe_change(before.as_ref(), &state)
            )
        }
    };
    // The highest number ever used, tombstones included, so a number is never
    // given twice.
    let top = ch
        .rows(
            &format!(
                "SELECT max(version) AS v FROM console.bi_board_version FINAL WHERE board = {}",
                SqlLiteral::from(id)
            ),
            None,
        )
        .await?;
    let next = top.first().map_or(0, |r| row_u32(r, "v")) + 1;
    ch.exec(
        &format!(
            "INSERT INTO console.bi_board_version (board, version, state_json, author_id, author_name, label) \
             VALUES ({}, {next}, {}, {}, {}, {})",
            SqlLiteral::from(id),
            SqlLiteral::from(json),
            SqlLiteral::from(author.id.as_str()),
            SqlLiteral::from(author.name.as_str()),
            SqlLiteral::from(label.as_str()),
        ),
        None,
    )
    .await?;
    prune(ch, id).await?;
    Ok(Some(next))
}

/// Tombstone every version of `id` beyond the newest [`KEEP`].
async fn prune(ch: &ChClient, id: &str) -> Result<(), ChError> {
    let old = ch
        .rows(
            &format!(
                "SELECT version FROM console.bi_board_version FINAL \
                 WHERE board = {} AND is_deleted = 0 ORDER BY version DESC LIMIT 1000 OFFSET {KEEP}",
                SqlLiteral::from(id)
            ),
            None,
        )
        .await?;
    if old.is_empty() {
        return Ok(());
    }
    let numbers: Vec<String> = old
        .iter()
        .map(|r| row_u32(r, "version").to_string())
        .collect();
    ch.exec(
        &format!(
            "INSERT INTO console.bi_board_version (board, version, state_json, is_deleted) \
             SELECT board, version, '', 1 FROM console.bi_board_version FINAL \
             WHERE board = {} AND is_deleted = 0 AND version IN ({})",
            SqlLiteral::from(id),
            numbers.join(", ")
        ),
        None,
    )
    .await
}

/// The history of dashboard `id`, newest first, each entry with what it
/// changed against the version before it.
///
/// # Errors
///
/// Returns [`ChError`] on a `ClickHouse` failure.
pub async fn list(ch: &ChClient, id: &str) -> Result<Vec<VersionEntry>, ChError> {
    ensure_bi_table(ch).await?;
    let rows = ch
        .rows(
            &format!(
                "SELECT version, author_name, label, toString(created_at) AS created_at, state_json \
                 FROM console.bi_board_version FINAL WHERE board = {} AND is_deleted = 0 \
                 ORDER BY version DESC LIMIT {}",
                SqlLiteral::from(id),
                KEEP + 1
            ),
            None,
        )
        .await?;
    let states: Vec<Option<BoardState>> = rows
        .iter()
        .map(|r| serde_json::from_str::<BoardState>(row_str(r, "state_json")).ok())
        .collect();
    Ok(rows
        .iter()
        .enumerate()
        .take(KEEP)
        .map(|(i, r)| {
            let before = states.get(i + 1).and_then(Option::as_ref);
            let now = states.get(i).and_then(Option::as_ref);
            VersionEntry {
                version: row_u32(r, "version"),
                author: row_str(r, "author_name").to_owned(),
                at: row_str(r, "created_at").to_owned(),
                summary: match row_str(r, "label") {
                    "" => now.map_or_else(String::new, |n| describe_change(before, n)),
                    label => label.to_owned(),
                },
                charts: now.map_or(0, |n| n.charts.len()),
            }
        })
        .collect())
}

/// One stored version of dashboard `id`: `None` when it is unknown, was
/// pruned or does not parse.
///
/// # Errors
///
/// Returns [`ChError`] on a `ClickHouse` failure.
pub async fn load(ch: &ChClient, id: &str, version: u32) -> Result<Option<BoardState>, ChError> {
    ensure_bi_table(ch).await?;
    let rows = ch
        .rows(
            &format!(
                "SELECT state_json FROM console.bi_board_version FINAL \
                 WHERE board = {} AND version = {version} AND is_deleted = 0 LIMIT 1",
                SqlLiteral::from(id)
            ),
            None,
        )
        .await?;
    Ok(rows
        .first()
        .and_then(|r| serde_json::from_str::<BoardState>(row_str(r, "state_json")).ok()))
}

/// One kept version as the assistant's undo reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stamp {
    /// Version number.
    pub version: u32,
    /// Principal id of the author (`Author::id`).
    pub author_id: String,
    /// The label the version was written with; empty for a plain save.
    pub label: String,
}

/// The kept versions of dashboard `id`, newest first, without their content.
///
/// # Errors
///
/// Returns [`ChError`] on a `ClickHouse` failure.
pub async fn stamps(ch: &ChClient, id: &str) -> Result<Vec<Stamp>, ChError> {
    ensure_bi_table(ch).await?;
    let rows = ch
        .rows(
            &format!(
                "SELECT version, author_id, label FROM console.bi_board_version FINAL \
                 WHERE board = {} AND is_deleted = 0 ORDER BY version DESC LIMIT {KEEP}",
                SqlLiteral::from(id)
            ),
            None,
        )
        .await?;
    Ok(rows
        .iter()
        .map(|r| Stamp {
            version: row_u32(r, "version"),
            author_id: row_str(r, "author_id").to_owned(),
            label: row_str(r, "label").to_owned(),
        })
        .collect())
}

/// Why [`undo_target`] found no assistant change to undo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoUndo {
    /// The newest change that is not an earlier undo is not the requester's
    /// assistant change: someone else's, the requester's own manual edit, or a
    /// version from before the assistant could undo.
    NotTheAssistants,
    /// No kept version can be undone.
    Nothing,
}

/// The version an assistant undo takes back, from `stamps` (newest first).
///
/// The walk skips the requester's earlier undos and the versions they named,
/// so a second undo goes one assistant change further back rather than
/// redoing the first. The first other version must carry [`ASSISTANT_MARK`]
/// and be the requester's, or the walk stops: a change by anyone else, a
/// manual edit, or an unmarked version is never undone.
///
/// # Errors
///
/// [`NoUndo::Nothing`] when no kept version is the requester's assistant change
/// still open to undo, [`NoUndo::NotTheAssistants`] when such a change exists
/// but the first other version is not it.
pub fn undo_target(stamps: &[Stamp], requester: &str) -> Result<u32, NoUndo> {
    // Checked over every kept version, before the walk: a board with no open
    // assistant change of the requester's has nothing to undo, and the walk
    // would otherwise call a manual edit or someone else's change "not the
    // assistants'" (AI-21).
    if !has_open_assistant_change(stamps, requester) {
        return Err(NoUndo::Nothing);
    }
    let mut undone: HashSet<u32> = HashSet::new();
    for stamp in stamps {
        if let Some(named) = undo_names(&stamp.label) {
            if stamp.author_id != requester {
                return Err(NoUndo::NotTheAssistants);
            }
            undone.insert(named);
            continue;
        }
        if undone.contains(&stamp.version) {
            continue;
        }
        if stamp.author_id == requester && stamp.label.starts_with(ASSISTANT_MARK) {
            return Ok(stamp.version);
        }
        return Err(NoUndo::NotTheAssistants);
    }
    Err(NoUndo::Nothing)
}

/// The version an `Assistant undo of v<n>` label names, if `label` is one.
fn undo_names(label: &str) -> Option<u32> {
    label
        .strip_prefix(ASSISTANT_UNDO_PREFIX)
        .and_then(|n| n.parse::<u32>().ok())
}

/// Whether the requester has an assistant change that an undo could still take
/// back: a version labelled [`ASSISTANT_MARK`], authored by the requester, and
/// not named by one of the requester's own undo labels.
fn has_open_assistant_change(stamps: &[Stamp], requester: &str) -> bool {
    let undone: HashSet<u32> = stamps
        .iter()
        .filter(|s| s.author_id == requester)
        .filter_map(|s| undo_names(&s.label))
        .collect();
    stamps.iter().any(|s| {
        s.author_id == requester
            && s.label.starts_with(ASSISTANT_MARK)
            && !undone.contains(&s.version)
    })
}

/// The version just before `version` in `stamps` (newest first): the one an
/// undo of `version` goes back to. `None` when `version` is the oldest kept.
#[must_use]
pub fn version_before(stamps: &[Stamp], version: u32) -> Option<u32> {
    stamps
        .iter()
        .skip_while(|s| s.version != version)
        .nth(1)
        .map(|s| s.version)
}

#[cfg(test)]
mod undo_tests {
    use super::*;

    fn s(version: u32, author: &str, label: &str) -> Stamp {
        Stamp {
            version,
            author_id: author.to_owned(),
            label: label.to_owned(),
        }
    }

    const ME: &str = "me";

    #[test]
    fn the_newest_assistant_change_by_the_requester_is_the_target() {
        let stamps = [
            s(3, ME, "Assistant: layout"),
            s(2, ME, ""),
            s(1, ME, "Created"),
        ];
        assert_eq!(undo_target(&stamps, ME), Ok(3));
        assert_eq!(version_before(&stamps, 3), Some(2));
    }

    #[test]
    fn undo_twice_goes_back_two_assistant_changes_not_a_redo() {
        // v5 and v6 were the assistant's; the first undo wrote v7 (back to v5's
        // state, from before v6), labelled for v6.
        let after_first = [
            s(7, ME, "Assistant undo of v6"),
            s(6, ME, "Assistant: chart moved"),
            s(5, ME, "Assistant: chart renamed"),
            s(4, ME, ""),
        ];
        assert_eq!(undo_target(&after_first, ME), Ok(5));
        assert_eq!(version_before(&after_first, 5), Some(4));
    }

    #[test]
    fn the_requesters_own_manual_edit_above_an_assistant_change_blocks_undo() {
        let stamps = [s(4, ME, ""), s(3, ME, "Assistant: layout")];
        assert_eq!(undo_target(&stamps, ME), Err(NoUndo::NotTheAssistants));
    }

    #[test]
    fn someone_elses_change_above_an_assistant_change_blocks_undo() {
        let stamps = [s(4, "other", ""), s(3, ME, "Assistant: layout")];
        assert_eq!(undo_target(&stamps, ME), Err(NoUndo::NotTheAssistants));
    }

    #[test]
    fn an_undo_label_written_by_someone_else_blocks_undo() {
        let stamps = [
            s(4, "other", "Assistant undo of v3"),
            s(3, ME, "Assistant: layout"),
        ];
        assert_eq!(undo_target(&stamps, ME), Err(NoUndo::NotTheAssistants));
    }

    #[test]
    fn a_manual_only_board_has_nothing_to_undo() {
        let stamps = [s(2, ME, ""), s(1, ME, "Created")];
        assert_eq!(undo_target(&stamps, ME), Err(NoUndo::Nothing));
    }

    #[test]
    fn a_board_whose_only_marks_are_another_persons_has_nothing_to_undo() {
        let stamps = [s(2, "other", "Assistant: layout")];
        assert_eq!(undo_target(&stamps, ME), Err(NoUndo::Nothing));
    }

    #[test]
    fn a_marked_change_already_undone_under_a_manual_edit_has_nothing_to_undo() {
        // v2 was the assistant's; the requester's undo wrote v3 back to v1, and
        // a manual edit (v4) sits on top. Nothing of the requester's is open.
        let stamps = [
            s(4, ME, ""),
            s(3, ME, "Assistant undo of v2"),
            s(2, ME, "Assistant: layout"),
            s(1, ME, "Created"),
        ];
        assert_eq!(undo_target(&stamps, ME), Err(NoUndo::Nothing));
    }

    #[test]
    fn no_kept_version_means_nothing_to_undo() {
        assert_eq!(undo_target(&[], ME), Err(NoUndo::Nothing));
    }

    #[test]
    fn the_oldest_kept_version_has_no_version_to_go_back_to() {
        let stamps = [s(2, ME, "Assistant: layout"), s(1, ME, "Created")];
        assert_eq!(undo_target(&stamps, ME), Ok(2));
        assert_eq!(version_before(&stamps, 1), None);
        assert_eq!(version_before(&stamps[..1], 2), None);
    }
}

/// Drop the history of dashboards removed for good.
///
/// # Errors
///
/// Returns [`ChError`] on a `ClickHouse` failure.
pub async fn remove_history(ch: &ChClient, boards: &[String]) -> Result<(), ChError> {
    if boards.is_empty() {
        return Ok(());
    }
    let list = boards
        .iter()
        .map(|b| SqlLiteral::from(b.as_str()).to_string())
        .collect::<Vec<_>>()
        .join(", ");
    ch.exec(
        &format!(
            "INSERT INTO console.bi_board_version (board, version, state_json, is_deleted) \
             SELECT board, version, '', 1 FROM console.bi_board_version FINAL \
             WHERE is_deleted = 0 AND board IN ({list})"
        ),
        None,
    )
    .await
}

/// What changed from `before` to `now`, in a few words: "Created" for the
/// first, otherwise the parts that differ, or "Changed" when none of the named
/// parts does.
#[must_use]
pub fn describe_change(before: Option<&BoardState>, now: &BoardState) -> String {
    let Some(before) = before else {
        return "Created".to_owned();
    };
    let mut parts: Vec<String> = Vec::new();
    if before.name != now.name {
        parts.push("renamed".to_owned());
    }
    if before.description != now.description {
        parts.push("description".to_owned());
    }
    if before.layout != now.layout || before.phone_layout != now.phone_layout {
        parts.push("layout".to_owned());
    }
    if before.filters != now.filters {
        parts.push("filters".to_owned());
    }
    if before.tabs != now.tabs {
        parts.push("tabs".to_owned());
    }
    if before.theme != now.theme || before.font != now.font {
        parts.push("theme".to_owned());
    }
    if before.refresh_seconds != now.refresh_seconds
        || before.grain != now.grain
        || before.params != now.params
    {
        parts.push("settings".to_owned());
    }
    let had = |id: &str| before.charts.iter().find(|c| c.id == id);
    let added = now.charts.iter().filter(|c| had(&c.id).is_none()).count();
    let removed = before
        .charts
        .iter()
        .filter(|c| !now.charts.iter().any(|n| n.id == c.id))
        .count();
    let edited = now
        .charts
        .iter()
        .filter(|c| had(&c.id).is_some_and(|b| b.spec != c.spec))
        .count();
    for (n, what) in [(added, "added"), (removed, "removed"), (edited, "edited")] {
        if n > 0 {
            parts.push(format!("{n} chart{} {what}", if n == 1 { "" } else { "s" }));
        }
    }
    if parts.is_empty() {
        return "Changed".to_owned();
    }
    let joined = parts.join(", ");
    let mut chars = joined.chars();
    chars.next().map_or_else(String::new, |f| {
        f.to_uppercase().collect::<String>() + chars.as_str()
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn state(name: &str, charts: &[(&str, i32)]) -> BoardState {
        BoardState {
            v: 1,
            name: name.to_owned(),
            description: String::new(),
            layout: LayoutMap::new(),
            filters: Vec::new(),
            refresh_seconds: None,
            grain: String::new(),
            params: Vec::new(),
            tabs: Vec::new(),
            phone_layout: Vec::new(),
            theme: String::new(),
            font: String::new(),
            charts: charts
                .iter()
                .map(|(id, n)| StateChart {
                    id: (*id).to_owned(),
                    title: (*id).to_owned(),
                    created_by: "ui".to_owned(),
                    spec: serde_json::json!({ "n": n }),
                })
                .collect(),
        }
    }

    #[test]
    fn the_first_version_is_created_and_a_rename_is_named() {
        let first = state("A", &[]);
        assert_eq!(describe_change(None, &first), "Created");
        assert_eq!(describe_change(Some(&first), &state("B", &[])), "Renamed");
    }

    #[test]
    fn added_removed_and_edited_charts_are_counted() {
        let before = state("A", &[("u1", 1), ("u2", 1), ("u3", 1)]);
        let now = state("A", &[("u1", 1), ("u2", 2), ("u4", 1), ("u5", 1)]);
        assert_eq!(
            describe_change(Some(&before), &now),
            "2 charts added, 1 chart removed, 1 chart edited"
        );
    }

    /// `BI-17` part A (D6): a change of theme or font is named, and a state
    /// stored before the fields existed reads as the console's own.
    #[test]
    fn a_change_of_theme_or_font_is_named_theme() {
        let before = state("A", &[]);
        let mut now = before.clone();
        now.theme = "dark".to_owned();
        assert_eq!(describe_change(Some(&before), &now), "Theme");
        now.font = "inter".to_owned();
        now.name = "B".to_owned();
        assert_eq!(describe_change(Some(&before), &now), "Renamed, theme");
        let old: BoardState = serde_json::from_str(r#"{"v":1,"name":"A"}"#).unwrap();
        assert_eq!((old.theme.as_str(), old.font.as_str()), ("", ""));
        let json = serde_json::to_string(&before).unwrap();
        assert!(!json.contains("theme") && !json.contains("font"), "{json}");
    }

    #[test]
    fn a_state_with_no_named_difference_is_just_changed() {
        let s = state("A", &[]);
        assert_eq!(describe_change(Some(&s), &s.clone()), "Changed");
    }

    #[test]
    fn a_state_round_trips_and_leaves_sharing_out() {
        let json = serde_json::to_string(&state("A", &[("u1", 1)])).unwrap();
        assert!(!json.contains("public"), "{json}");
        assert!(!json.contains("embed"), "{json}");
        assert!(!json.contains("folder"), "{json}");
        assert!(!json.contains("owner"), "{json}");
        let back: BoardState = serde_json::from_str(&json).unwrap();
        assert_eq!(back, state("A", &[("u1", 1)]));
    }
}
