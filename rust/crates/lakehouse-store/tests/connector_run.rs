//! Integration tests for `lakehouse_store::connector_run` against a real
//! Postgres (`SRC-11` tasks 1; same setup as `tests/connectors.rs`).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use lakehouse_test_support as _;

use lakehouse_store::StoreError;
use lakehouse_store::connector_run::{
    AttemptReport, EndReason, ErrorClass, LogEvent, LogLine, RUN_HISTORY_LIMIT, RunStatus,
    RunTrigger, add_log_line, end_run, end_timed_out_run, get_run_log, list_runs, purge_older_than,
    record_attempt, run_status, settle_cancelled_run, settle_run, start_run,
};
use sqlx::PgPool;
use time::{Duration, OffsetDateTime};

const PG: &str = "conn-pg-lakehouse";
const S3: &str = "conn-s3-warehouse";

fn failed(table: &str, attempt: i32, at: OffsetDateTime, wait: Option<i32>) -> AttemptReport<'_> {
    AttemptReport {
        table,
        target: "",
        attempt,
        started_at: at,
        ended_at: at + Duration::seconds(2),
        rows: 0,
        error_class: Some(ErrorClass::Unreachable),
        wait_seconds: wait,
    }
}

/// `SRC-11` D5/D7: a run with two attempts at one table keeps each attempt
/// and the wait between them, totals the rows of the attempt that
/// succeeded, and renders the log in the order things happened.
#[sqlx::test(migrations = "../../migrations")]
async fn a_run_with_two_attempts_keeps_each_attempt_and_its_totals(
    pool: PgPool,
) -> sqlx::Result<()> {
    let t0 = OffsetDateTime::now_utc() - Duration::minutes(10);
    assert!(
        start_run(&pool, PG, "run-a", RunTrigger::Schedule, None, t0)
            .await
            .unwrap()
    );
    assert!(
        record_attempt(
            &pool,
            PG,
            "run-a",
            &failed("public.orders", 1, t0, Some(60))
        )
        .await
        .unwrap()
    );
    let second = AttemptReport {
        table: "public.orders",
        target: "",
        attempt: 2,
        started_at: t0 + Duration::seconds(62),
        ended_at: t0 + Duration::seconds(65),
        rows: 120,
        error_class: None,
        wait_seconds: None,
    };
    assert!(record_attempt(&pool, PG, "run-a", &second).await.unwrap());
    assert!(
        end_run(
            &pool,
            PG,
            "run-a",
            RunStatus::Succeeded,
            EndReason::Completed,
            t0 + Duration::seconds(66)
        )
        .await
        .unwrap()
    );

    let runs = list_runs(&pool, PG, RUN_HISTORY_LIMIT).await.unwrap();
    assert_eq!(runs.len(), 1);
    let run = &runs[0];
    assert_eq!(
        (
            run.status.as_str(),
            run.trigger.as_str(),
            run.attempts,
            run.rows_loaded
        ),
        ("succeeded", "schedule", 2, 120)
    );
    assert_eq!(run.duration_seconds, Some(66));
    assert_eq!(run.end_reason.as_deref(), Some("completed"));

    let log = get_run_log(&pool, PG, "run-a").await.unwrap().unwrap();
    assert_eq!(log.attempts.len(), 2);
    assert_eq!(log.attempts[0].error_class.as_deref(), Some("unreachable"));
    assert_eq!(log.attempts[0].wait_seconds, Some(60));
    assert_eq!(log.attempts[1].result, "succeeded");
    let events: Vec<&str> = log.lines.iter().map(|l| l.event.as_str()).collect();
    assert_eq!(
        events,
        [
            "run_started",
            "attempt",
            "retry_wait",
            "attempt",
            "run_ended"
        ]
    );
    let text = log.to_text();
    assert_eq!(text.lines().count(), 1 + log.lines.len());
    assert!(
        text.contains("table public.orders, attempt 1: failed, the source could not be reached")
    );
    assert!(text.contains("table public.orders: next attempt in 1 min"));
    assert!(text.contains("table public.orders, attempt 2: loaded 120 rows in 3 s"));
    Ok(())
}

/// `SRC-50` (`0165`): `not_signed_in` is stored, read back and worded in
/// fixed text, and is not retried.
#[sqlx::test(migrations = "../../migrations")]
async fn a_not_signed_in_attempt_is_stored_worded_and_not_retried(
    pool: PgPool,
) -> sqlx::Result<()> {
    assert!(!ErrorClass::NotSignedIn.is_transient());
    assert_eq!(ErrorClass::NotSignedIn.as_str(), "not_signed_in");
    let t0 = OffsetDateTime::now_utc() - Duration::minutes(5);
    assert!(
        start_run(&pool, PG, "run-signed-out", RunTrigger::Schedule, None, t0)
            .await
            .unwrap()
    );
    let report = AttemptReport {
        error_class: Some(ErrorClass::NotSignedIn),
        wait_seconds: None,
        ..failed("tickets", 1, t0 + Duration::seconds(1), None)
    };
    assert!(
        record_attempt(&pool, PG, "run-signed-out", &report)
            .await
            .unwrap()
    );
    let log = get_run_log(&pool, PG, "run-signed-out")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        log.attempts[0].error_class.as_deref(),
        Some("not_signed_in")
    );
    let text = log.to_text();
    assert!(text.contains("the connector is not signed in"), "{text}");
    Ok(())
}

/// `SRC-82` (`0178`): `tls_failed` is stored, read back and worded in fixed
/// text, and is not retried.
#[sqlx::test(migrations = "../../migrations")]
async fn a_refused_certificate_attempt_is_stored_worded_and_not_retried(
    pool: PgPool,
) -> sqlx::Result<()> {
    assert!(!ErrorClass::TlsFailed.is_transient());
    assert_eq!(ErrorClass::TlsFailed.as_str(), "tls_failed");
    assert_eq!(ErrorClass::parse("tls_failed"), Some(ErrorClass::TlsFailed));
    let t0 = OffsetDateTime::now_utc() - Duration::minutes(5);
    assert!(
        start_run(&pool, PG, "run-certificate", RunTrigger::Schedule, None, t0)
            .await
            .unwrap()
    );
    let report = AttemptReport {
        error_class: Some(ErrorClass::TlsFailed),
        wait_seconds: None,
        ..failed("tickets", 1, t0 + Duration::seconds(1), None)
    };
    assert!(
        record_attempt(&pool, PG, "run-certificate", &report)
            .await
            .unwrap()
    );
    let log = get_run_log(&pool, PG, "run-certificate")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(log.attempts[0].error_class.as_deref(), Some("tls_failed"));
    let text = log.to_text();
    assert!(
        text.contains("the source's certificate could not be verified"),
        "{text}"
    );
    Ok(())
}

/// `SRC-3` slice 1 review, BLOCKER 1 (`0097`): `permission_missing` and
/// `rate_limited` are stored, read back and worded in fixed text, and only
/// the second is retried. A word outside the list is still refused by the
/// database (the CHECK of `0072`, widened).
#[sqlx::test(migrations = "../../migrations")]
async fn the_two_saas_classes_are_stored_worded_and_retried_only_for_the_rate_limit(
    pool: PgPool,
) -> sqlx::Result<()> {
    assert!(!ErrorClass::PermissionMissing.is_transient());
    assert!(ErrorClass::RateLimited.is_transient());
    assert_eq!(ErrorClass::PermissionMissing.as_str(), "permission_missing");
    assert_eq!(ErrorClass::RateLimited.as_str(), "rate_limited");
    let t0 = OffsetDateTime::now_utc() - Duration::minutes(5);
    assert!(
        start_run(&pool, PG, "run-saas", RunTrigger::Schedule, None, t0)
            .await
            .unwrap()
    );
    for (attempt, class, wait) in [
        (1, ErrorClass::RateLimited, Some(60)),
        (2, ErrorClass::PermissionMissing, None),
    ] {
        let report = AttemptReport {
            error_class: Some(class),
            wait_seconds: wait,
            ..failed(
                "tickets",
                attempt,
                t0 + Duration::seconds(i64::from(attempt)),
                wait,
            )
        };
        assert!(
            record_attempt(&pool, PG, "run-saas", &report)
                .await
                .unwrap()
        );
    }
    let log = get_run_log(&pool, PG, "run-saas").await.unwrap().unwrap();
    assert_eq!(log.attempts[0].error_class.as_deref(), Some("rate_limited"));
    assert_eq!(
        log.attempts[1].error_class.as_deref(),
        Some("permission_missing")
    );
    let text = log.to_text();
    assert!(
        text.contains("the source limited the rate of requests"),
        "{text}"
    );
    assert!(
        text.contains("the account lacks a permission at the source"),
        "{text}"
    );
    // The database itself still refuses a word that is not in the list.
    let refused = sqlx::query(
        "UPDATE connector_run_attempt SET error_class = 'made_up' WHERE run_id = 'run-saas'",
    )
    .execute(&pool)
    .await;
    assert!(refused.is_err());
    Ok(())
}

/// A report posted twice (the orchestrator did not see the answer) changes
/// nothing the second time, and the first report's facts stand.
#[sqlx::test(migrations = "../../migrations")]
async fn a_repeated_report_changes_nothing(pool: PgPool) -> sqlx::Result<()> {
    let t0 = OffsetDateTime::now_utc();
    assert!(
        start_run(&pool, PG, "run-r", RunTrigger::User, None, t0)
            .await
            .unwrap()
    );
    assert!(
        !start_run(&pool, PG, "run-r", RunTrigger::Schedule, None, t0)
            .await
            .unwrap()
    );
    let attempt = failed("t", 1, t0, None);
    assert!(record_attempt(&pool, PG, "run-r", &attempt).await.unwrap());
    assert!(!record_attempt(&pool, PG, "run-r", &attempt).await.unwrap());
    assert!(
        end_run(
            &pool,
            PG,
            "run-r",
            RunStatus::Failed,
            EndReason::TableFailed,
            t0
        )
        .await
        .unwrap()
    );
    assert!(
        !end_run(
            &pool,
            PG,
            "run-r",
            RunStatus::Succeeded,
            EndReason::Completed,
            t0
        )
        .await
        .unwrap()
    );
    let log = get_run_log(&pool, PG, "run-r").await.unwrap().unwrap();
    assert_eq!(log.run.trigger, "user");
    assert_eq!(log.run.status, "failed");
    assert_eq!(log.run.attempts, 1);
    assert_eq!(log.run.rows_loaded, 0, "a failed attempt adds no rows");
    assert_eq!(log.lines.len(), 3, "start, one attempt, end");
    Ok(())
}

/// A run belongs to one connector: another connector's report is refused and
/// its log is not readable through another connector's id.
#[sqlx::test(migrations = "../../migrations")]
async fn a_run_cannot_be_reported_or_read_through_another_connector(
    pool: PgPool,
) -> sqlx::Result<()> {
    let t0 = OffsetDateTime::now_utc();
    start_run(&pool, PG, "run-x", RunTrigger::Other, None, t0)
        .await
        .unwrap();
    let err = start_run(&pool, S3, "run-x", RunTrigger::Other, None, t0)
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::Conflict), "{err:?}");
    let err = record_attempt(&pool, S3, "run-x", &failed("t", 1, t0, None))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::NotFound), "{err:?}");
    let err = end_run(&pool, S3, "run-x", RunStatus::Failed, EndReason::Other, t0)
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::NotFound), "{err:?}");
    assert!(get_run_log(&pool, S3, "run-x").await.unwrap().is_none());
    assert!(get_run_log(&pool, PG, "run-nope").await.unwrap().is_none());
    assert_eq!(
        list_runs(&pool, S3, 50).await.unwrap(),
        [] as [lakehouse_store::connector_run::RunSummary; 0]
    );
    assert_eq!(
        run_status(&pool, PG, "run-x").await.unwrap().as_deref(),
        Some("running")
    );
    assert_eq!(run_status(&pool, S3, "run-x").await.unwrap(), None);
    Ok(())
}

/// D7: the history is the newest 50 of THIS connector, however many runs
/// there are and whatever other connectors ran.
#[sqlx::test(migrations = "../../migrations")]
async fn the_history_is_the_newest_fifty_runs_of_the_connector(pool: PgPool) -> sqlx::Result<()> {
    let base = OffsetDateTime::now_utc() - Duration::hours(2);
    for n in 0..55 {
        start_run(
            &pool,
            PG,
            &format!("run-{n:02}"),
            RunTrigger::Schedule,
            None,
            base + Duration::minutes(n),
        )
        .await
        .unwrap();
    }
    for n in 0..3 {
        start_run(
            &pool,
            S3,
            &format!("other-{n}"),
            RunTrigger::User,
            None,
            base + Duration::minutes(n),
        )
        .await
        .unwrap();
    }
    let runs = list_runs(&pool, PG, RUN_HISTORY_LIMIT).await.unwrap();
    assert_eq!(runs.len(), 50);
    assert_eq!(runs[0].run_id, "run-54");
    assert_eq!(runs[49].run_id, "run-05", "the five oldest are not listed");
    assert!(runs.iter().all(|r| r.run_id.starts_with("run-")));
    assert_eq!(
        list_runs(&pool, S3, RUN_HISTORY_LIMIT).await.unwrap().len(),
        3
    );
    Ok(())
}

/// D5/D6: the daily job removes log lines and attempts older than the
/// cutoff, only those, and keeps the runs with their totals.
#[sqlx::test(migrations = "../../migrations")]
async fn retention_removes_old_lines_and_attempts_and_keeps_the_runs(
    pool: PgPool,
) -> sqlx::Result<()> {
    let now = OffsetDateTime::now_utc();
    let old = now - Duration::days(40);
    let recent = now - Duration::days(1);
    for (run, at) in [("run-old", old), ("run-new", recent)] {
        start_run(&pool, PG, run, RunTrigger::Schedule, None, at)
            .await
            .unwrap();
        let attempt = AttemptReport {
            table: "t",
            target: "",
            attempt: 1,
            started_at: at,
            ended_at: at + Duration::seconds(1),
            rows: 7,
            error_class: None,
            wait_seconds: None,
        };
        record_attempt(&pool, PG, run, &attempt).await.unwrap();
        end_run(
            &pool,
            PG,
            run,
            RunStatus::Succeeded,
            EndReason::Completed,
            at + Duration::seconds(2),
        )
        .await
        .unwrap();
    }
    let purged = purge_older_than(&pool, now - Duration::days(30))
        .await
        .unwrap();
    assert_eq!((purged.lines, purged.attempts), (3, 1));

    let old_log = get_run_log(&pool, PG, "run-old").await.unwrap().unwrap();
    assert!(old_log.lines.is_empty() && old_log.attempts.is_empty());
    assert_eq!((old_log.run.attempts, old_log.run.rows_loaded), (1, 7));
    let new_log = get_run_log(&pool, PG, "run-new").await.unwrap().unwrap();
    assert_eq!((new_log.lines.len(), new_log.attempts.len()), (3, 1));
    assert_eq!(list_runs(&pool, PG, 50).await.unwrap().len(), 2);
    Ok(())
}

/// A report that contradicts itself is refused and writes nothing; a log
/// event that needs a table or a count and has none is refused too.
#[sqlx::test(migrations = "../../migrations")]
async fn contradictory_reports_are_refused(pool: PgPool) -> sqlx::Result<()> {
    let t0 = OffsetDateTime::now_utc();
    start_run(&pool, PG, "run-c", RunTrigger::User, None, t0)
        .await
        .unwrap();
    let mut wait_on_success = failed("t", 1, t0, Some(60));
    wait_on_success.error_class = None;
    let zero = AttemptReport {
        attempt: 0,
        ..failed("t", 1, t0, None)
    };
    for report in [wait_on_success, zero] {
        let err = record_attempt(&pool, PG, "run-c", &report)
            .await
            .unwrap_err();
        assert!(matches!(err, StoreError::Validation(_)), "{err:?}");
    }
    let err = add_log_line(
        &pool,
        PG,
        "run-c",
        LogEvent::ColumnsLeftOut,
        Some("t"),
        None,
        t0,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, StoreError::Validation(_)), "{err:?}");
    let err = end_run(&pool, PG, "run-c", RunStatus::Running, EndReason::Other, t0)
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::Validation(_)), "{err:?}");
    add_log_line(
        &pool,
        PG,
        "run-c",
        LogEvent::ColumnsLeftOut,
        Some("t"),
        Some(2),
        t0,
    )
    .await
    .unwrap();
    add_log_line(&pool, PG, "run-c", LogEvent::ReportGap, None, None, t0)
        .await
        .unwrap();
    let log = get_run_log(&pool, PG, "run-c").await.unwrap().unwrap();
    assert_eq!(
        log.attempts,
        [] as [lakehouse_store::connector_run::AttemptRecord; 0]
    );
    assert_eq!(log.lines.len(), 3);
    assert!(log.lines[1].text.contains("2 columns left out"));
    Ok(())
}

/// The sensor settles a run the orchestrator never closed, leaves a run that
/// already ended (here `paused`) alone, and invents nothing for a run it has
/// no record of.
#[sqlx::test(migrations = "../../migrations")]
async fn the_sensor_settles_only_a_run_still_running(pool: PgPool) -> sqlx::Result<()> {
    let t0 = OffsetDateTime::now_utc();
    start_run(&pool, PG, "run-open", RunTrigger::Schedule, None, t0)
        .await
        .unwrap();
    start_run(&pool, PG, "run-paused", RunTrigger::Other, None, t0)
        .await
        .unwrap();
    end_run(
        &pool,
        PG,
        "run-paused",
        RunStatus::Paused,
        EndReason::ConnectorPaused,
        t0,
    )
    .await
    .unwrap();
    settle_run(&pool, PG, "run-open", false, t0).await.unwrap();
    settle_run(&pool, PG, "run-paused", true, t0).await.unwrap();
    settle_run(&pool, PG, "run-unknown", true, t0)
        .await
        .unwrap();
    assert_eq!(
        run_status(&pool, PG, "run-open").await.unwrap().as_deref(),
        Some("failed")
    );
    assert_eq!(
        run_status(&pool, PG, "run-paused")
            .await
            .unwrap()
            .as_deref(),
        Some("paused")
    );
    assert_eq!(run_status(&pool, PG, "run-unknown").await.unwrap(), None);
    Ok(())
}

/// `SRC-73` (QA `LH-SRC-6-53`): settle a failed run from the orchestrator and
/// return its recorded reason and last log line.
async fn settled_failure(pool: &PgPool, run: &str, t0: OffsetDateTime) -> (String, String) {
    settle_run(pool, PG, run, false, t0 + Duration::minutes(5))
        .await
        .unwrap();
    let log = get_run_log(pool, PG, run).await.unwrap().unwrap();
    assert_eq!(log.run.status, "failed", "the status stays failed");
    let ended: Vec<&LogLine> = log
        .lines
        .iter()
        .filter(|line| line.event == "run_ended")
        .collect();
    assert_eq!(ended.len(), 1, "the record is closed once");
    (log.run.end_reason.clone().unwrap(), ended[0].text.clone())
}

/// `SRC-73` D1: a failed attempt with no wait is a table's final failure, so
/// the run settles as `table_failed`.
#[sqlx::test(migrations = "../../migrations")]
async fn a_failed_run_with_a_table_out_of_attempts_settles_as_table_failed(
    pool: PgPool,
) -> sqlx::Result<()> {
    let t0 = OffsetDateTime::now_utc() - Duration::minutes(10);
    start_run(&pool, PG, "run-final", RunTrigger::Schedule, None, t0)
        .await
        .unwrap();
    record_attempt(&pool, PG, "run-final", &failed("orders", 1, t0, None))
        .await
        .unwrap();
    let (reason, line) = settled_failure(&pool, "run-final", t0).await;
    assert_eq!(reason, "table_failed");
    assert_eq!(line, "run ended: failed, a table failed");
    Ok(())
}

/// `SRC-73` D2, the `c7190cdd` shape: the last attempt announced a wait and
/// no next attempt exists, so the orchestrator stopped the run, not the
/// table.
#[sqlx::test(migrations = "../../migrations")]
async fn a_failed_run_stopped_during_a_retry_wait_settles_as_other_and_says_so(
    pool: PgPool,
) -> sqlx::Result<()> {
    let t0 = OffsetDateTime::now_utc() - Duration::minutes(10);
    start_run(&pool, PG, "run-waiting", RunTrigger::Schedule, None, t0)
        .await
        .unwrap();
    record_attempt(&pool, PG, "run-waiting", &failed("orders", 1, t0, Some(60)))
        .await
        .unwrap();
    let (reason, line) = settled_failure(&pool, "run-waiting", t0).await;
    assert_eq!(reason, "other");
    assert_eq!(
        line,
        "run ended: failed, the run stopped while a table waited for its next attempt"
    );
    Ok(())
}

/// `SRC-73` D2, the shape of a healthy connector whose process tree ended:
/// only succeeded attempts, later tables never started, nothing failed.
#[sqlx::test(migrations = "../../migrations")]
async fn a_failed_run_with_only_succeeded_attempts_settles_as_other_with_no_table_failed(
    pool: PgPool,
) -> sqlx::Result<()> {
    let t0 = OffsetDateTime::now_utc() - Duration::minutes(10);
    start_run(&pool, PG, "run-partial", RunTrigger::Schedule, None, t0)
        .await
        .unwrap();
    let loaded = AttemptReport {
        error_class: None,
        wait_seconds: None,
        rows: 10,
        ..failed("orders", 1, t0, None)
    };
    record_attempt(&pool, PG, "run-partial", &loaded)
        .await
        .unwrap();
    let (reason, line) = settled_failure(&pool, "run-partial", t0).await;
    assert_eq!(reason, "other");
    assert_eq!(
        line,
        "run ended: failed, the run stopped before every table finished; no table failed"
    );
    Ok(())
}

/// `SRC-73` D2: a run that reported no attempt at all invents no failure.
#[sqlx::test(migrations = "../../migrations")]
async fn a_failed_run_with_no_attempts_settles_as_other_with_no_table_failed(
    pool: PgPool,
) -> sqlx::Result<()> {
    let t0 = OffsetDateTime::now_utc() - Duration::minutes(10);
    start_run(&pool, PG, "run-bare", RunTrigger::Schedule, None, t0)
        .await
        .unwrap();
    let (reason, line) = settled_failure(&pool, "run-bare", t0).await;
    assert_eq!(reason, "other");
    assert_eq!(
        line,
        "run ended: failed, the run stopped before every table finished; no table failed"
    );
    Ok(())
}

/// `SRC-73` D1/D2: attempt 1 waited, attempt 2 ran and failed with no wait.
/// The earlier wait has a later attempt, so the final failure wins.
#[sqlx::test(migrations = "../../migrations")]
async fn a_later_final_failure_wins_over_an_earlier_retry_wait(pool: PgPool) -> sqlx::Result<()> {
    let t0 = OffsetDateTime::now_utc() - Duration::minutes(10);
    start_run(&pool, PG, "run-exhausted", RunTrigger::Schedule, None, t0)
        .await
        .unwrap();
    record_attempt(
        &pool,
        PG,
        "run-exhausted",
        &failed("orders", 1, t0, Some(60)),
    )
    .await
    .unwrap();
    record_attempt(
        &pool,
        PG,
        "run-exhausted",
        &failed("orders", 2, t0 + Duration::seconds(62), None),
    )
    .await
    .unwrap();
    let (reason, line) = settled_failure(&pool, "run-exhausted", t0).await;
    assert_eq!(reason, "table_failed");
    assert_eq!(line, "run ended: failed, a table failed");
    Ok(())
}

/// `SRC-75`: an attempt held for a schema decision. Its step succeeds on
/// purpose (`SRC-8` D7); the attempt is stored as failed with no wait.
fn held(table: &str, at: OffsetDateTime) -> AttemptReport<'_> {
    AttemptReport {
        error_class: Some(ErrorClass::SchemaDecisionPending),
        ..failed(table, 1, at, None)
    }
}

/// `SRC-75`: settle a succeeded run from the orchestrator and return its
/// recorded status, reason and last log line.
async fn settled_success(pool: &PgPool, run: &str, t0: OffsetDateTime) -> (String, String, String) {
    settle_run(pool, PG, run, true, t0 + Duration::minutes(5))
        .await
        .unwrap();
    let log = get_run_log(pool, PG, run).await.unwrap().unwrap();
    let last = log.lines.last().unwrap();
    assert_eq!(last.event, "run_ended", "the end is the last line");
    (
        log.run.status.clone(),
        log.run.end_reason.clone().unwrap(),
        last.text.clone(),
    )
}

/// `SRC-75` D1 (QA `TC-1698`, `LH-SRC-3-09`): a run that succeeded while a
/// table was held stays `succeeded`/`completed`, and its last line says the
/// table was held instead of "all tables were processed".
#[sqlx::test(migrations = "../../migrations")]
async fn a_succeeded_run_with_a_held_table_says_so_in_its_last_line(
    pool: PgPool,
) -> sqlx::Result<()> {
    let t0 = OffsetDateTime::now_utc() - Duration::minutes(10);
    start_run(&pool, PG, "run-held", RunTrigger::Schedule, None, t0)
        .await
        .unwrap();
    record_attempt(&pool, PG, "run-held", &loaded("companies", "", 5, t0))
        .await
        .unwrap();
    record_attempt(&pool, PG, "run-held", &held("contacts", t0))
        .await
        .unwrap();
    let (status, reason, line) = settled_success(&pool, "run-held", t0).await;
    assert_eq!(
        (status.as_str(), reason.as_str()),
        ("succeeded", "completed")
    );
    assert_eq!(
        line,
        "run ended: succeeded, 1 table held for a schema decision"
    );

    start_run(&pool, PG, "run-held-2", RunTrigger::Schedule, None, t0)
        .await
        .unwrap();
    for table in ["contacts", "deals"] {
        record_attempt(&pool, PG, "run-held-2", &held(table, t0))
            .await
            .unwrap();
    }
    let (_, _, line) = settled_success(&pool, "run-held-2", t0).await;
    assert_eq!(
        line,
        "run ended: succeeded, 2 tables held for a schema decision"
    );
    // `SRC-75` D2: the run list carries the same count for the console.
    let held: Vec<(String, i64)> = list_runs(&pool, PG, 10)
        .await
        .unwrap()
        .into_iter()
        .map(|run| (run.run_id, run.held_tables))
        .collect();
    assert_eq!(
        held,
        [("run-held-2".to_owned(), 2), ("run-held".to_owned(), 1)]
    );
    Ok(())
}

/// `SRC-75` D1: a run that succeeded with no held table keeps the fixed
/// phrase of `completed`.
#[sqlx::test(migrations = "../../migrations")]
async fn a_succeeded_run_without_a_held_table_says_all_tables_were_processed(
    pool: PgPool,
) -> sqlx::Result<()> {
    let t0 = OffsetDateTime::now_utc() - Duration::minutes(10);
    start_run(&pool, PG, "run-ok", RunTrigger::Schedule, None, t0)
        .await
        .unwrap();
    record_attempt(&pool, PG, "run-ok", &loaded("orders", "", 5, t0))
        .await
        .unwrap();
    let (status, reason, line) = settled_success(&pool, "run-ok", t0).await;
    assert_eq!(
        (status.as_str(), reason.as_str()),
        ("succeeded", "completed")
    );
    assert_eq!(line, "run ended: succeeded, all tables were processed");
    let runs = list_runs(&pool, PG, 1).await.unwrap();
    assert_eq!(runs[0].held_tables, 0);
    Ok(())
}

/// `SRC-75` D3: a held table is not a table that failed, so a failed run
/// whose only failed attempt is held does not settle as `table_failed`.
#[sqlx::test(migrations = "../../migrations")]
async fn a_failed_run_whose_only_failed_attempt_is_held_is_not_table_failed(
    pool: PgPool,
) -> sqlx::Result<()> {
    let t0 = OffsetDateTime::now_utc() - Duration::minutes(10);
    start_run(&pool, PG, "run-held-fail", RunTrigger::Schedule, None, t0)
        .await
        .unwrap();
    record_attempt(&pool, PG, "run-held-fail", &held("contacts", t0))
        .await
        .unwrap();
    let (reason, line) = settled_failure(&pool, "run-held-fail", t0).await;
    assert_eq!(reason, "other");
    assert_eq!(
        line,
        "run ended: failed, the run stopped before every table finished; no table failed"
    );
    Ok(())
}

/// `SRC-43` (#485 review, round 2 (R2)): a run the orchestrator ended as
/// cancelled, before its limit, is settled as `failed` with the reason
/// `other`. The record has no word for cancelled and `table_failed` would
/// invent a cause. A run that already ended and one with no record are left
/// alone, and a second call writes nothing.
#[sqlx::test(migrations = "../../migrations")]
async fn a_cancelled_run_still_running_is_settled_as_failed_with_no_reason_invented(
    pool: PgPool,
) -> sqlx::Result<()> {
    let t0 = OffsetDateTime::now_utc();
    start_run(&pool, PG, "run-open", RunTrigger::Schedule, None, t0)
        .await
        .unwrap();
    start_run(&pool, PG, "run-done", RunTrigger::Schedule, None, t0)
        .await
        .unwrap();
    end_run(
        &pool,
        PG,
        "run-done",
        RunStatus::Succeeded,
        EndReason::Completed,
        t0,
    )
    .await
    .unwrap();
    settle_cancelled_run(&pool, PG, "run-open", t0)
        .await
        .unwrap();
    settle_cancelled_run(&pool, PG, "run-done", t0)
        .await
        .unwrap();
    settle_cancelled_run(&pool, PG, "run-unknown", t0)
        .await
        .unwrap();
    // A second call on the run the first one closed writes nothing: the row
    // is no longer `running`.
    settle_cancelled_run(&pool, PG, "run-open", t0)
        .await
        .unwrap();
    let runs = list_runs(&pool, PG, RUN_HISTORY_LIMIT).await.unwrap();
    let open = runs.iter().find(|r| r.run_id == "run-open").unwrap();
    assert_eq!(open.status, "failed", "a cancelled run is failed");
    assert_eq!(
        open.end_reason.as_deref(),
        Some("other"),
        "no cause is invented for it"
    );
    let done = runs.iter().find(|r| r.run_id == "run-done").unwrap();
    assert_eq!(done.status, "succeeded", "a run that ended keeps its end");
    assert_eq!(done.end_reason.as_deref(), Some("completed"));
    assert_eq!(run_status(&pool, PG, "run-unknown").await.unwrap(), None);

    let log = get_run_log(&pool, PG, "run-open").await.unwrap().unwrap();
    let ended: Vec<&LogLine> = log
        .lines
        .iter()
        .filter(|line| line.event == "run_ended")
        .collect();
    assert_eq!(ended.len(), 1, "the record is closed once");
    assert_eq!(
        ended[0].text,
        "run ended: failed, no further reason is recorded"
    );
    Ok(())
}

/// QA `TC-1702` (`SRC-39`): a run that outlived its limit ends as failed
/// with its own word (`timed_out`), not "a table failed", and its last log
/// line says the limit.
#[sqlx::test(migrations = "../../migrations")]
async fn a_run_past_its_limit_ends_as_failed_with_the_limit_in_its_last_log_line(
    pool: PgPool,
) -> sqlx::Result<()> {
    let t0 = OffsetDateTime::now_utc() - Duration::hours(6);
    assert!(
        start_run(&pool, PG, "run-long", RunTrigger::Schedule, None, t0)
            .await
            .unwrap()
    );
    assert!(
        end_timed_out_run(&pool, PG, "run-long", 21_600, t0 + Duration::hours(6))
            .await
            .unwrap()
    );

    let runs = list_runs(&pool, PG, RUN_HISTORY_LIMIT).await.unwrap();
    assert_eq!(runs[0].status, "failed");
    assert_eq!(runs[0].end_reason.as_deref(), Some("timed_out"));
    let log = get_run_log(&pool, PG, "run-long").await.unwrap().unwrap();
    assert_eq!(
        log.lines.last().unwrap().text,
        "run ended: failed, the run did not finish in 6 h and was stopped"
    );
    Ok(())
}

/// A run that already ended keeps its own end, and a run with no record is
/// left alone: nothing is invented for either.
#[sqlx::test(migrations = "../../migrations")]
async fn a_run_that_already_ended_or_has_no_record_is_left_alone_by_the_time_limit(
    pool: PgPool,
) -> sqlx::Result<()> {
    let t0 = OffsetDateTime::now_utc() - Duration::minutes(10);
    start_run(&pool, PG, "run-done", RunTrigger::Schedule, None, t0)
        .await
        .unwrap();
    end_run(
        &pool,
        PG,
        "run-done",
        RunStatus::Succeeded,
        EndReason::Completed,
        t0 + Duration::seconds(30),
    )
    .await
    .unwrap();

    assert!(
        !end_timed_out_run(&pool, PG, "run-done", 21_600, t0 + Duration::hours(7))
            .await
            .unwrap()
    );
    assert!(
        !end_timed_out_run(&pool, PG, "run-unknown", 21_600, t0)
            .await
            .unwrap()
    );
    let runs = list_runs(&pool, PG, RUN_HISTORY_LIMIT).await.unwrap();
    assert_eq!(runs[0].status, "succeeded");
    assert_eq!(runs[0].end_reason.as_deref(), Some("completed"));
    Ok(())
}

/// `SRC-11` review 1 BLOCKER 2: a refresh or clear names its table in the run
/// record (the run list says "Clear · public.orders", `SRC-10` decision 5);
/// any other run has none, and a table on another trigger is refused.
#[sqlx::test(migrations = "../../migrations")]
async fn a_refresh_or_clear_run_keeps_its_table_and_no_other_run_has_one(
    pool: PgPool,
) -> sqlx::Result<()> {
    let t0 = OffsetDateTime::now_utc();
    start_run(
        &pool,
        PG,
        "run-clear",
        RunTrigger::Clear,
        Some("public.orders"),
        t0,
    )
    .await
    .unwrap();
    start_run(
        &pool,
        PG,
        "run-sched",
        RunTrigger::Schedule,
        None,
        t0 + Duration::seconds(1),
    )
    .await
    .unwrap();
    let err = start_run(
        &pool,
        PG,
        "run-bad",
        RunTrigger::Schedule,
        Some("public.orders"),
        t0,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, StoreError::Validation(_)), "{err:?}");
    assert_eq!(run_status(&pool, PG, "run-bad").await.unwrap(), None);

    let runs = list_runs(&pool, PG, RUN_HISTORY_LIMIT).await.unwrap();
    assert_eq!(
        runs.iter()
            .map(|r| (r.run_id.as_str(), r.table.as_deref()))
            .collect::<Vec<_>>(),
        [("run-sched", None), ("run-clear", Some("public.orders"))]
    );
    let log = get_run_log(&pool, PG, "run-clear").await.unwrap().unwrap();
    assert_eq!(log.run.table.as_deref(), Some("public.orders"));
    Ok(())
}

fn loaded<'a>(table: &'a str, target: &'a str, rows: i64, at: OffsetDateTime) -> AttemptReport<'a> {
    AttemptReport {
        table,
        target,
        attempt: 1,
        started_at: at,
        ended_at: at + Duration::seconds(21),
        rows,
        error_class: None,
        wait_seconds: None,
    }
}

/// `SRC-70` (`LH-SRC-10-51`): one source object loaded into two Bronze tables
/// is two attempts, two log lines naming their tables, and the run's rows
/// are the sum of both; a repeat of one target's report is still dropped.
#[sqlx::test(migrations = "../../migrations")]
async fn two_targets_of_one_object_are_two_attempts_and_their_rows_add_up(
    pool: PgPool,
) -> sqlx::Result<()> {
    let t0 = OffsetDateTime::now_utc() - Duration::minutes(5);
    assert!(
        start_run(&pool, PG, "run-targets", RunTrigger::Schedule, None, t0)
            .await
            .unwrap()
    );
    let append = loaded("qa.qa_orders", "qa_src10_append_1106", 106, t0);
    let replace = loaded("qa.qa_orders", "qa_src10_replace_1106", 100, t0);
    assert!(
        record_attempt(&pool, PG, "run-targets", &append)
            .await
            .unwrap()
    );
    assert!(
        record_attempt(&pool, PG, "run-targets", &replace)
            .await
            .unwrap()
    );
    assert!(
        !record_attempt(&pool, PG, "run-targets", &append)
            .await
            .unwrap()
    );
    let log = get_run_log(&pool, PG, "run-targets")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(log.attempts.len(), 2);
    assert_eq!(log.attempts[0].target, "qa_src10_append_1106");
    assert_eq!(log.attempts[1].target, "qa_src10_replace_1106");
    assert_eq!(log.run.attempts, 2);
    assert_eq!(log.run.rows_loaded, 206);
    let text = log.to_text();
    let first = "table qa.qa_orders into qa_src10_append_1106, attempt 1: loaded 106 rows";
    let second = "table qa.qa_orders into qa_src10_replace_1106, attempt 1: loaded 100 rows";
    assert!(text.contains(first), "{text}");
    assert!(text.contains(second), "{text}");
    Ok(())
}

/// `SRC-70`: a report with no target keeps today's line text and is stored
/// with an empty target, the meaning every row before `0175` has.
#[sqlx::test(migrations = "../../migrations")]
async fn an_attempt_without_a_target_keeps_the_old_line_text(pool: PgPool) -> sqlx::Result<()> {
    let t0 = OffsetDateTime::now_utc() - Duration::minutes(5);
    assert!(
        start_run(&pool, PG, "run-no-target", RunTrigger::Schedule, None, t0)
            .await
            .unwrap()
    );
    let report = loaded("public.orders", "", 5, t0);
    assert!(
        record_attempt(&pool, PG, "run-no-target", &report)
            .await
            .unwrap()
    );
    let log = get_run_log(&pool, PG, "run-no-target")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(log.attempts[0].target, "");
    let text = log.to_text();
    let want = "table public.orders, attempt 1: loaded 5 rows in 21 s";
    assert!(text.contains(want), "{text}");
    Ok(())
}
