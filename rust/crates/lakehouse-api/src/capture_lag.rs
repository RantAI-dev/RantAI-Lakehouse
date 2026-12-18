//! What "lag" means for a change-capture connector, and when it alerts
//! (`SRC-4` slice 4, decisions S4-c and S4-d; feature page decisions 6 and 7).
//!
//! The orchestrator observes and this API decides, as for pipeline lag
//! (`pipeline_lag`): the orchestrator posts a table's backlog and the source
//! commit time of the last change it applied, and the functions here turn
//! those and the connector's state into one of five answers. Every function
//! takes `now` as a parameter, so a test pins a time instead of waiting for
//! one and nothing here reads a clock.
//!
//! # A silent source (`SRC-53`)
//!
//! A capture that lost its source keeps `running` and writes nothing, so its
//! topics are empty like those of a quiet source. `Debezium`'s heartbeat tells
//! them apart: when the last one is older than [`HEARTBEAT_STALE`]
//! ([`Silence`]), a table is behind by the time since the later of its last
//! applied change and the silence's start (the last heartbeat, or the last
//! resume when that is later), and is not "up to date". A connector with no
//! heartbeat yet is judged as before.
//!
//! # A pause is not lag (`SRC-80`)
//!
//! No number counts time before the connector's last resume: every time a lag
//! is counted from, and the time of a "not known since", is floored at it.
//! Without that floor a capture resumed after a long pause read as behind by
//! the whole pause (a pause of 2 h 18 min raised a false alert).
//!
//! # The five answers ([`TableLag`])
//!
//! - **Paused**: a person paused the connector. No number: a pause is not lag.
//! - **Not known yet**: nothing was ever reported for the table.
//! - **Not known since `<time>`**: the newest backlog report is older than
//!   [`STALE_AFTER`], which means the orchestrator is not reporting. The last
//!   number is not shown as if it were current (principle 2).
//! - **Up to date**: the backlog was 0 while `Kafka Connect` said `running`. A
//!   backlog of 0 alone proves nothing: with `Kafka Connect` stopped, nothing
//!   reaches the topic either.
//! - **Behind by `n` seconds**: now minus the later of the last applied
//!   change's source time and the last moment the table was up to date. The
//!   later of the two keeps a table that was quiet for a day, then got one
//!   change, from reading a day behind: it was up to date until that change
//!   was made. The number is an upper bound, never smaller than the true lag
//!   (caught up at 1000, a change made at 1020 not yet applied, now 1030: the
//!   number is 30 s, the true lag 10 s). Slice 4 review SHOULD-FIX 1.

use lakehouse_store::capture_lag::CaptureTable;
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

/// A backlog report older than this is "not known since". The sensor reports
/// every 30 seconds, so two minutes allows a few missed ticks.
pub const STALE_AFTER: Duration = Duration::minutes(2);

/// A heartbeat older than this means the source gave no sign of life.
/// `Debezium` writes one every 30 seconds, so three minutes allows a few missed
/// ones.
pub const HEARTBEAT_STALE: Duration = Duration::minutes(3);

/// A capture that stopped giving signs of life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Silence {
    /// The last heartbeat read.
    pub heartbeat_at: OffsetDateTime,
    /// The time the silence counts from: that heartbeat, or the end of a later
    /// pause.
    pub since: OffsetDateTime,
}

/// Whether the capture is silent at `now`. A connector that never gave a
/// heartbeat is not: there is nothing to measure it by. The time of a pause is
/// not silence, so the age counts from the later of the last heartbeat and the
/// last resume.
#[must_use]
pub fn silence(
    heartbeat_at: Option<OffsetDateTime>,
    resumed_at: Option<OffsetDateTime>,
    now: OffsetDateTime,
) -> Option<Silence> {
    let heartbeat_at = heartbeat_at?;
    let since = resumed_at.map_or(heartbeat_at, |resumed| resumed.max(heartbeat_at));
    (now - since > HEARTBEAT_STALE).then_some(Silence {
        heartbeat_at,
        since,
    })
}

/// One table's lag, in the words the console shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableLag {
    /// A person paused the connector.
    Paused,
    /// Nothing was reported for the table yet.
    NotKnownYet,
    /// The newest backlog report is older than [`STALE_AFTER`].
    NotKnownSince {
        /// When the newest backlog report was made, or the last resume when
        /// that is later (`SRC-80`: a pause is not time unknown).
        since: OffsetDateTime,
    },
    /// Backlog 0 while `Kafka Connect` was running.
    UpToDate,
    /// Behind the source by this many seconds.
    Behind {
        /// Whole seconds, never negative.
        seconds: i64,
    },
}

/// One table's lag at `now`. `running` is whether `Kafka Connect` says the
/// connector runs; `paused_by_person` whether a person paused it; `silent` the
/// capture's [`silence`]; `resumed_at` the connector's last resume, before which
/// no number or "not known since" counts (`SRC-80`).
#[must_use]
pub fn table_lag(
    table: Option<&CaptureTable>,
    running: bool,
    paused_by_person: bool,
    silent: Option<Silence>,
    resumed_at: Option<OffsetDateTime>,
    now: OffsetDateTime,
) -> TableLag {
    if paused_by_person {
        return TableLag::Paused;
    }
    let Some(table) = table else {
        return TableLag::NotKnownYet;
    };
    let Some(observed_at) = table.observed_at else {
        return TableLag::NotKnownYet;
    };
    if now - observed_at > STALE_AFTER {
        // `SRC-80`: staleness is judged on the report, but the time counted
        // from is not before the resume.
        let since = resumed_at.map_or(observed_at, |resumed| resumed.max(observed_at));
        return TableLag::NotKnownSince { since };
    }
    if let Some(silent) = silent {
        // `SRC-80`: from the silence's start (the heartbeat, or the resume when
        // later), not from the heartbeat: the heartbeat can predate a pause.
        let anchor = table
            .last_source_ts
            .map_or(silent.since, |changed| changed.max(silent.since));
        return behind(anchor, now);
    }
    if running && table.backlog == Some(0) {
        return TableLag::UpToDate;
    }
    // The later of the two times: see the module doc.
    let anchor = match (table.last_source_ts, table.caught_up_at) {
        (Some(changed), Some(caught_up)) => changed.max(caught_up),
        (Some(only), None) | (None, Some(only)) => only,
        (None, None) => return TableLag::NotKnownYet,
    };
    // `SRC-80`: a table resumed and then stopped before a new "caught up" must
    // not read behind by the whole pause.
    let anchor = resumed_at.map_or(anchor, |resumed| anchor.max(resumed));
    behind(anchor, now)
}

fn behind(anchor: OffsetDateTime, now: OffsetDateTime) -> TableLag {
    TableLag::Behind {
        seconds: (now - anchor).whole_seconds().max(0),
    }
}

/// The lag of every table the connector selects, in the order given. A
/// selected table with no stored row is "not known yet".
#[must_use]
pub fn tables_lag(
    selected: &[String],
    stored: &[CaptureTable],
    running: bool,
    paused_by_person: bool,
    silent: Option<Silence>,
    resumed_at: Option<OffsetDateTime>,
    now: OffsetDateTime,
) -> Vec<(String, TableLag)> {
    selected
        .iter()
        .map(|name| {
            let row = stored.iter().find(|row| &row.table_name == name);
            let lag = table_lag(row, running, paused_by_person, silent, resumed_at, now);
            (name.clone(), lag)
        })
        .collect()
}

/// The worst table: the one furthest behind, with its seconds. `None` when no
/// table is behind by a number.
#[must_use]
pub fn worst(lags: &[(String, TableLag)]) -> Option<(&str, i64)> {
    lags.iter()
        .filter_map(|(name, lag)| match lag {
            TableLag::Behind { seconds } => Some((name.as_str(), *seconds)),
            _ => None,
        })
        .max_by_key(|(_, seconds)| *seconds)
}

/// What one evaluation of a connector's lag against its limit asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LagAlert {
    /// Nothing to do: no change of state, or not enough is known to say.
    Nothing,
    /// The lag passed the limit while no alert was open.
    Crossed {
        /// The worst table.
        table: String,
        /// Its lag, in seconds; for a table whose lag is not known, the time
        /// since it last was.
        seconds: i64,
        /// Set when the lag is not known, rather than a number over the limit.
        not_known_since: Option<OffsetDateTime>,
    },
    /// The lag is back under the limit while an alert was open.
    BackUnder,
}

/// Compare `lags` with the limit at `now`. `open` is whether an alert has fired
/// and not been answered. A crossing needs one table over the limit, or one
/// whose lag has not been known for longer than the limit (`SRC-53`: a capture
/// nobody can measure must not stay quiet); "back under" needs
/// every table to be known (up to date, or behind by no more than the limit):
/// a table whose lag is not known is not a reason to say the problem is over.
/// Paused tables are not evaluated (the caller skips a paused connector).
#[must_use]
pub fn alert_step(
    open: bool,
    limit_minutes: i32,
    lags: &[(String, TableLag)],
    now: OffsetDateTime,
) -> LagAlert {
    let limit_seconds = i64::from(limit_minutes) * 60;
    // A number over the limit says more than "not known", so it comes first.
    let over = worst(lags)
        .filter(|(_, seconds)| *seconds > limit_seconds)
        .map(|(table, seconds)| (table, seconds, None))
        .or_else(|| {
            unknown_longest(lags, now)
                .filter(|(_, seconds, _)| *seconds > limit_seconds)
                .map(|(table, seconds, since)| (table, seconds, Some(since)))
        });
    if let Some((table, seconds, not_known_since)) = over {
        return if open {
            LagAlert::Nothing
        } else {
            LagAlert::Crossed {
                table: table.to_owned(),
                seconds,
                not_known_since,
            }
        };
    }
    let all_known = lags
        .iter()
        .all(|(_, lag)| matches!(lag, TableLag::UpToDate | TableLag::Behind { .. }));
    if open && all_known {
        LagAlert::BackUnder
    } else {
        LagAlert::Nothing
    }
}

/// The table whose lag has not been known for the longest, with the seconds
/// since and the time itself.
fn unknown_longest(
    lags: &[(String, TableLag)],
    now: OffsetDateTime,
) -> Option<(&str, i64, OffsetDateTime)> {
    lags.iter()
        .filter_map(|(name, lag)| match lag {
            TableLag::NotKnownSince { since } => {
                Some((name.as_str(), (now - *since).whole_seconds(), *since))
            }
            _ => None,
        })
        .max_by_key(|(_, seconds, _)| *seconds)
}

/// The text of the alert for a crossing, in fixed words: the connector, the
/// worst table, its lag in whole minutes (or since when it is not known) and the
/// limit. Names, times and numbers only. `console_base` is the deployment's
/// console address (`SRC-71`, QA `LH-SRC-7-09`): with it the link is a full
/// address, without it the path alone.
#[must_use]
pub fn crossed_text(
    connector_name: &str,
    connector_id: &str,
    table: &str,
    seconds: i64,
    not_known_since: Option<OffsetDateTime>,
    limit_minutes: i32,
    console_base: Option<&str>,
) -> String {
    let path = format!("/connectors/{connector_id}");
    let link = lakehouse_alerts::console_link(console_base, &path);
    if let Some(since) = not_known_since {
        let since = since
            .replace_nanosecond(0)
            .ok()
            .and_then(|whole| whole.format(&Rfc3339).ok())
            .unwrap_or_else(|| "an unreadable time".to_owned());
        return format!(
            "Connector {connector_name} ({connector_id}): the lag of change capture of {table} is \
             not known since {since}, longer than the limit of {limit_minutes} min. View: {link}",
        );
    }
    format!(
        "Connector {connector_name} ({connector_id}): change capture of {table} is {} min behind \
         the source, over the limit of {limit_minutes} min. View: {link}",
        seconds / 60,
    )
}

/// The text of the alert for "back under". `console_base` as in
/// [`crossed_text`].
#[must_use]
pub fn back_under_text(
    connector_name: &str,
    connector_id: &str,
    limit_minutes: i32,
    console_base: Option<&str>,
) -> String {
    let path = format!("/connectors/{connector_id}");
    let link = lakehouse_alerts::console_link(console_base, &path);
    format!(
        "Connector {connector_name} ({connector_id}): change capture is back under the limit of \
         {limit_minutes} min. View: {link}",
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn at(secs: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1_700_000_000 + secs).unwrap()
    }

    fn row(
        last: Option<i64>,
        caught_up: Option<i64>,
        backlog: Option<i64>,
        observed: Option<i64>,
    ) -> CaptureTable {
        CaptureTable {
            table_name: "public.orders".to_owned(),
            last_source_ts: last.map(at),
            caught_up_at: caught_up.map(at),
            backlog,
            observed_at: observed.map(at),
        }
    }

    #[test]
    fn a_paused_connector_has_no_number() {
        let r = row(Some(0), Some(0), Some(5), Some(10));
        assert_eq!(
            table_lag(Some(&r), true, true, None, None, at(20)),
            TableLag::Paused
        );
    }

    #[test]
    fn a_table_nobody_reported_is_not_known_yet() {
        assert_eq!(
            table_lag(None, true, false, None, None, at(0)),
            TableLag::NotKnownYet
        );
        // A last-change report alone proves nobody is looking at the backlog.
        let r = row(Some(0), None, None, None);
        assert_eq!(
            table_lag(Some(&r), true, false, None, None, at(5)),
            TableLag::NotKnownYet
        );
    }

    #[test]
    fn a_backlog_report_with_no_time_to_count_from_is_not_known_yet() {
        let r = row(None, None, Some(7), Some(0));
        assert_eq!(
            table_lag(Some(&r), true, false, None, None, at(10)),
            TableLag::NotKnownYet
        );
    }

    #[test]
    fn an_old_report_is_not_known_since_its_time_whatever_it_said() {
        let r = row(Some(0), Some(0), Some(0), Some(0));
        assert_eq!(
            table_lag(Some(&r), true, false, None, None, at(121)),
            TableLag::NotKnownSince { since: at(0) }
        );
        // Exactly two minutes is still current.
        assert_eq!(
            table_lag(Some(&r), true, false, None, None, at(120)),
            TableLag::UpToDate
        );
    }

    #[test]
    fn an_empty_topic_is_up_to_date_only_while_kafka_connect_runs() {
        let r = row(None, Some(50), Some(0), Some(50));
        assert_eq!(
            table_lag(Some(&r), true, false, None, None, at(60)),
            TableLag::UpToDate
        );
        // Stopped: nothing reaches the topic either, so 0 proves nothing; the
        // lag counts from the last moment the table was known up to date.
        assert_eq!(
            table_lag(Some(&r), false, false, None, None, at(100)),
            TableLag::Behind { seconds: 50 }
        );
    }

    #[test]
    fn lag_counts_from_the_later_of_the_last_change_and_the_last_caught_up_time() {
        // Quiet for a long time (caught up at 1000), then one change made at 900
        // is applied: the later time, 1000, is the anchor.
        let r = row(Some(900), Some(1000), Some(3), Some(1010));
        assert_eq!(
            table_lag(Some(&r), true, false, None, None, at(1030)),
            TableLag::Behind { seconds: 30 }
        );
        // The last change is later than the last caught-up time.
        let r = row(Some(1020), Some(1000), Some(3), Some(1025));
        assert_eq!(
            table_lag(Some(&r), true, false, None, None, at(1030)),
            TableLag::Behind { seconds: 10 }
        );
    }

    #[test]
    fn a_change_time_in_the_future_never_gives_a_negative_lag() {
        let r = row(Some(500), None, Some(1), Some(100));
        assert_eq!(
            table_lag(Some(&r), true, false, None, None, at(110)),
            TableLag::Behind { seconds: 0 }
        );
    }

    fn lags(values: &[(&str, TableLag)]) -> Vec<(String, TableLag)> {
        values.iter().map(|(n, l)| ((*n).to_owned(), *l)).collect()
    }

    #[test]
    fn the_worst_table_is_the_one_furthest_behind() {
        let l = lags(&[
            ("a", TableLag::Behind { seconds: 10 }),
            ("b", TableLag::Behind { seconds: 90 }),
            ("c", TableLag::UpToDate),
            ("d", TableLag::NotKnownYet),
        ]);
        assert_eq!(worst(&l), Some(("b", 90)));
        assert_eq!(worst(&lags(&[("c", TableLag::UpToDate)])), None);
    }

    #[test]
    fn the_alert_fires_once_when_the_limit_is_passed_and_not_again_while_open() {
        let over = lags(&[("a", TableLag::Behind { seconds: 61 })]);
        assert_eq!(
            alert_step(false, 1, &over, at(0)),
            LagAlert::Crossed {
                table: "a".to_owned(),
                seconds: 61,
                not_known_since: None
            }
        );
        assert_eq!(alert_step(true, 1, &over, at(0)), LagAlert::Nothing);
        // Exactly at the limit is not over it.
        let at_limit = lags(&[("a", TableLag::Behind { seconds: 60 })]);
        assert_eq!(alert_step(false, 1, &at_limit, at(0)), LagAlert::Nothing);
    }

    #[test]
    fn the_second_alert_says_back_under_once_and_only_when_every_table_is_known() {
        let under = lags(&[
            ("a", TableLag::UpToDate),
            ("b", TableLag::Behind { seconds: 30 }),
        ]);
        assert_eq!(alert_step(true, 1, &under, at(0)), LagAlert::BackUnder);
        assert_eq!(alert_step(false, 1, &under, at(0)), LagAlert::Nothing);
        let unknown = lags(&[
            ("a", TableLag::UpToDate),
            ("b", TableLag::NotKnownSince { since: at(0) }),
        ]);
        assert_eq!(alert_step(true, 1, &unknown, at(0)), LagAlert::Nothing);
    }

    #[test]
    fn an_unknown_table_does_not_hide_another_table_that_is_over() {
        let l = lags(&[
            ("a", TableLag::NotKnownYet),
            ("b", TableLag::Behind { seconds: 7200 }),
        ]);
        assert!(matches!(
            alert_step(false, 15, &l, at(0)),
            LagAlert::Crossed { seconds: 7200, .. }
        ));
    }

    #[test]
    fn the_texts_hold_only_names_and_numbers() {
        assert_eq!(
            crossed_text("Orders DB", "conn-1", "public.orders", 125, None, 1, None),
            "Connector Orders DB (conn-1): change capture of public.orders is 2 min behind the \
             source, over the limit of 1 min. View: /connectors/conn-1"
        );
        assert_eq!(
            back_under_text("Orders DB", "conn-1", 1, None),
            "Connector Orders DB (conn-1): change capture is back under the limit of 1 min. \
             View: /connectors/conn-1"
        );
    }

    /// `SRC-71` / `LH-SRC-7-09`: with the console's address the link is a full
    /// address in all three texts.
    #[test]
    fn the_texts_link_by_the_full_address_when_a_base_is_given() {
        let base = Some("https://lakehouse.example.com");
        let link = "View: https://lakehouse.example.com/connectors/conn-1";
        let behind = crossed_text("Orders DB", "conn-1", "public.orders", 125, None, 1, base);
        let not_known = crossed_text("Orders DB", "conn-1", "t", 1200, Some(at(0)), 15, base);
        let back = back_under_text("Orders DB", "conn-1", 1, base);
        for text in [behind, not_known, back] {
            assert!(text.ends_with(link), "{text}");
        }
    }

    #[test]
    fn tables_with_no_stored_row_are_not_known_yet() {
        let stored = vec![row(Some(0), Some(0), Some(0), Some(0))];
        let selected = vec!["public.orders".to_owned(), "public.items".to_owned()];
        let l = tables_lag(&selected, &stored, true, false, None, None, at(10));
        assert_eq!(l[0].1, TableLag::UpToDate);
        assert_eq!(l[1].1, TableLag::NotKnownYet);
    }

    /// `SRC-53`: with the heartbeat stale, an empty topic no longer reads up to
    /// date; the lag counts from the later of the last change and the heartbeat.
    #[test]
    fn a_silent_capture_is_behind_even_with_nothing_waiting() {
        let r = row(Some(100), Some(500), Some(0), Some(500));
        let silent = silence(Some(at(300)), None, at(500));
        assert_eq!(
            table_lag(Some(&r), true, false, silent, None, at(500)),
            TableLag::Behind { seconds: 200 }
        );
        let fresh = silence(Some(at(400)), None, at(500));
        assert_eq!(fresh, None);
        assert_eq!(
            table_lag(Some(&r), true, false, fresh, None, at(500)),
            TableLag::UpToDate
        );
    }

    /// `SRC-80`, the QA case: heartbeat and last change before a pause, resumed
    /// three minutes ago. The pause is not lag, so no alert.
    #[test]
    fn a_silent_capture_resumed_after_a_pause_counts_from_the_resume() {
        let r = row(Some(0), Some(0), Some(0), Some(9_400));
        let resumed = Some(at(9_000));
        let silent = silence(Some(at(0)), resumed, at(9_400));
        assert!(silent.is_some());
        let lag = table_lag(Some(&r), true, false, silent, resumed, at(9_400));
        assert_eq!(lag, TableLag::Behind { seconds: 400 });
        let l = lags(&[("public.orders", lag)]);
        assert_eq!(alert_step(false, 15, &l, at(9_400)), LagAlert::Nothing);
    }

    #[test]
    fn a_stopped_table_resumed_after_a_pause_is_behind_from_the_resume() {
        let r = row(Some(0), Some(0), Some(0), Some(9_090));
        assert_eq!(
            table_lag(Some(&r), false, false, None, Some(at(9_000)), at(9_100)),
            TableLag::Behind { seconds: 100 }
        );
    }

    #[test]
    fn a_report_unknown_since_before_the_resume_counts_from_the_resume() {
        let r = row(Some(0), Some(0), Some(0), Some(0));
        let resumed = Some(at(9_000));
        let lag = table_lag(Some(&r), true, false, None, resumed, at(9_300));
        assert_eq!(lag, TableLag::NotKnownSince { since: at(9_000) });
        let l = lags(&[("public.orders", lag)]);
        assert_eq!(
            alert_step(false, 1, &l, at(9_300)),
            LagAlert::Crossed {
                table: "public.orders".to_owned(),
                seconds: 300,
                not_known_since: Some(at(9_000))
            }
        );
    }

    #[test]
    fn a_change_after_the_resume_still_counts_from_that_change() {
        let r = row(Some(9_200), Some(0), Some(0), Some(9_490));
        let resumed = Some(at(9_000));
        let silent = silence(Some(at(0)), resumed, at(9_500));
        assert_eq!(
            table_lag(Some(&r), true, false, silent, resumed, at(9_500)),
            TableLag::Behind { seconds: 300 }
        );
    }

    #[test]
    fn silence_needs_a_heartbeat_and_does_not_count_a_pause() {
        assert_eq!(silence(None, None, at(10_000)), None);
        assert_eq!(silence(None, Some(at(0)), at(10_000)), None);
        // Exactly three minutes is not yet silent.
        assert_eq!(silence(Some(at(0)), None, at(180)), None);
        // Just resumed after a long pause: nothing is expected yet.
        assert_eq!(silence(Some(at(0)), Some(at(9_900)), at(10_000)), None);
        assert_eq!(
            silence(Some(at(0)), Some(at(9_000)), at(10_000)),
            Some(Silence {
                heartbeat_at: at(0),
                since: at(9_000)
            })
        );
    }

    /// `SRC-53`: a lag nobody can measure crosses once it has been unknown for
    /// longer than the limit, says so in its own words, and is not "back under".
    #[test]
    fn a_lag_unknown_for_longer_than_the_limit_is_a_crossing() {
        let l = lags(&[
            ("a", TableLag::UpToDate),
            ("b", TableLag::NotKnownSince { since: at(0) }),
        ]);
        assert_eq!(alert_step(false, 15, &l, at(600)), LagAlert::Nothing);
        assert_eq!(
            alert_step(false, 15, &l, at(1200)),
            LagAlert::Crossed {
                table: "b".to_owned(),
                seconds: 1200,
                not_known_since: Some(at(0))
            }
        );
        assert_eq!(alert_step(true, 15, &l, at(1200)), LagAlert::Nothing);
        let known = lags(&[("a", TableLag::UpToDate), ("b", TableLag::UpToDate)]);
        assert_eq!(alert_step(true, 15, &known, at(1200)), LagAlert::BackUnder);
        assert_eq!(
            crossed_text(
                "Orders DB",
                "conn-1",
                "public.orders",
                1200,
                Some(at(0)),
                15,
                None
            ),
            "Connector Orders DB (conn-1): the lag of change capture of public.orders is not \
             known since 2023-11-14T22:13:20Z, longer than the limit of 15 min. View: \
             /connectors/conn-1"
        );
    }
}
