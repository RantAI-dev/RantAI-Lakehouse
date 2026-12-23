//! The product's own record of a connector run, of each attempt at each
//! table, and of the run's log (`SRC-11` decisions D5, D6, D7, D8; tables
//! `connector_run`, `connector_run_attempt`, `connector_run_log`, migration
//! `0072_connector_run_record.sql` -- read its header for the shape of each).
//!
//! # Who writes
//!
//! The API, from reports the orchestrator posts on its `ingest:read` service
//! path (`routes::connector_runs`). The orchestrator sends structured facts
//! and the fixed class words of [`ErrorClass`]; the log lines are rendered
//! HERE from them. So the log can only hold the product's own words, a
//! table name the connector's spec spells, and numbers: never a driver's, a
//! source's or the orchestrator's error text (`AGENTS.md` principle 4). The
//! migration's CHECK constraints repeat the closed lists, so a caller that
//! skipped the enums still cannot store free text in a class column.
//!
//! A run whose end was never reported is closed from the orchestrator's own
//! final status by [`settle_run`], [`settle_cancelled_run`] and
//! [`end_timed_out_run`].
//!
//! # Idempotence
//!
//! The orchestrator may post a report twice (a timeout it did not see the
//! answer to). A run start is a no-op the second time, an attempt is stored
//! once per `(run, table, attempt)` (the first report wins and writes the
//! log lines; the repeat writes nothing), and the end of a run is recorded
//! once. Each function says which.
//!
//! # Retention (D6)
//!
//! [`purge_older_than`] removes log lines and attempts only. The run rows
//! stay, with their totals, so the list of the last runs stays exact.

use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use time::OffsetDateTime;

use crate::schema_change::IsoTime;
use crate::{PgPool, StoreError};

/// How long a run's log and attempts are kept (`SRC-11` decision D5).
pub const LOG_RETENTION_DAYS: i64 = 30;

/// The most runs the history lists (`SRC-11` decision D7).
pub const RUN_HISTORY_LIMIT: i64 = 50;

/// What started a run (`SRC-11` decision D7). `other` is a run started from
/// the orchestrator's own screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunTrigger {
    /// The connector's schedule.
    Schedule,
    /// A person pressed "Run now".
    User,
    /// A person asked for a refresh of one table.
    Refresh,
    /// A person asked to clear one table.
    Clear,
    /// Anything else, such as a run launched in the orchestrator.
    Other,
}

impl RunTrigger {
    /// The value stored in `connector_run.trigger_kind` and sent on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Schedule => "schedule",
            Self::User => "user",
            Self::Refresh => "refresh",
            Self::Clear => "clear",
            Self::Other => "other",
        }
    }

    const fn phrase(self) -> &'static str {
        match self {
            Self::Schedule => "the schedule",
            Self::User => "a user",
            Self::Refresh => "a table refresh",
            Self::Clear => "a table clear",
            Self::Other => "the orchestrator",
        }
    }
}

/// How a run ended. `Running` is the state before the end is reported; it is
/// never a valid end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// No end reported yet.
    Running,
    /// Every table loaded.
    Succeeded,
    /// A table failed after its attempts.
    Failed,
    /// The connector was paused (`SRC-11` decision D13): nothing was loaded.
    Paused,
}

impl RunStatus {
    /// The value stored in `connector_run.status`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Paused => "paused",
        }
    }
}

/// Why a run ended, as a fixed word (`SRC-11` decision D5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    /// Every table was processed.
    Completed,
    /// A table failed and its attempts were used up (or it cannot be retried).
    TableFailed,
    /// The connector is paused.
    ConnectorPaused,
    /// The run outlived its limit and was stopped (`SRC-39`, QA `TC-1702`).
    TimedOut,
    /// None of the above.
    Other,
}

impl EndReason {
    /// The value stored in `connector_run.end_reason`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::TableFailed => "table_failed",
            Self::ConnectorPaused => "connector_paused",
            Self::TimedOut => "timed_out",
            Self::Other => "other",
        }
    }

    const fn phrase(self) -> &'static str {
        match self {
            Self::Completed => "all tables were processed",
            Self::TableFailed => "a table failed",
            Self::ConnectorPaused => "the connector is paused, nothing was loaded",
            Self::TimedOut => "the run did not finish in time and was stopped",
            Self::Other => "no further reason is recorded",
        }
    }
}

/// Last-line detail of a run the orchestrator stopped while a table waited
/// for its next attempt (`SRC-73`, QA `LH-SRC-6-53`).
const STOPPED_WAITING_PHRASE: &str = "the run stopped while a table waited for its next attempt";

/// Last-line detail of a run the orchestrator stopped with no table out of
/// attempts (`SRC-73`, QA `LH-SRC-6-53`).
const STOPPED_UNFINISHED_PHRASE: &str =
    "the run stopped before every table finished; no table failed";

/// The kind of a failed attempt: the fixed words of `SRC-11` decision D2,
/// the only description of a failure the log ever holds. The first four, and
/// `rate_limited`, are retried, the rest are not (`other` is an unclassified
/// failure and is not retried: an unknown failure is not guessed to be
/// transient). `permission_missing` and `rate_limited` came with `SRC-3`
/// (`0097`, slice 1 review BLOCKER 1); `not_signed_in` with `SRC-50` (`0165`);
/// `tls_failed` with `SRC-82` (`0178`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorClass {
    /// The source or the network cannot be reached.
    Unreachable,
    /// The source did not answer in time.
    Timeout,
    /// The source answered "busy" or with a server error.
    SourceBusy,
    /// One of the product's own services (its API or its store) could not be reached.
    ApiUnreachable,
    /// The source refused the sign-in.
    SignInRefused,
    /// The address is refused by the product's address check.
    AddressRefused,
    /// A source type or load mode the product does not support.
    Unsupported,
    /// A setting the product rejects.
    SettingRejected,
    /// The table waits for a schema decision.
    SchemaDecisionPending,
    /// An unclassified failure.
    Other,
    /// The source accepted the sign-in but the account lacks a permission the
    /// connector needs (`SRC-3`). Not retried: the answer stays the same.
    PermissionMissing,
    /// The source limited the rate of requests and still did after the
    /// bounded waits (`SRC-3` decision 13). Retried like `source_busy`.
    RateLimited,
    /// An OAuth authorization-code connector with no stored refresh token: it
    /// was signed out (or never signed in), so no token was sent and the
    /// provider refused nothing (`SRC-50`). Not retried: the answer stays the
    /// same until a person signs in.
    NotSignedIn,
    /// The source was reached but its certificate could not be verified
    /// (`SRC-82`): another DN or host name, or an untrusted issuer. Not
    /// retried: the certificate is the same on the next attempt. Any other
    /// TLS error keeps its own class, because it can be transient.
    TlsFailed,
}

impl ErrorClass {
    /// The value stored in `connector_run_attempt.error_class`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unreachable => "unreachable",
            Self::Timeout => "timeout",
            Self::SourceBusy => "source_busy",
            Self::ApiUnreachable => "api_unreachable",
            Self::SignInRefused => "sign_in_refused",
            Self::AddressRefused => "address_refused",
            Self::Unsupported => "unsupported",
            Self::SettingRejected => "setting_rejected",
            Self::SchemaDecisionPending => "schema_decision_pending",
            Self::Other => "other",
            Self::PermissionMissing => "permission_missing",
            Self::RateLimited => "rate_limited",
            Self::NotSignedIn => "not_signed_in",
            Self::TlsFailed => "tls_failed",
        }
    }

    /// Whether the class is one the run retries (`SRC-11` decision D2).
    #[must_use]
    pub const fn is_transient(self) -> bool {
        matches!(
            self,
            Self::Unreachable
                | Self::Timeout
                | Self::SourceBusy
                | Self::ApiUnreachable
                | Self::RateLimited
        )
    }

    /// The class whose stored word ([`Self::as_str`]) is `word`; `None` for
    /// any other word, so an unknown stored word is never guessed into a
    /// class.
    #[must_use]
    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "unreachable" => Some(Self::Unreachable),
            "timeout" => Some(Self::Timeout),
            "source_busy" => Some(Self::SourceBusy),
            "api_unreachable" => Some(Self::ApiUnreachable),
            "sign_in_refused" => Some(Self::SignInRefused),
            "address_refused" => Some(Self::AddressRefused),
            "unsupported" => Some(Self::Unsupported),
            "setting_rejected" => Some(Self::SettingRejected),
            "schema_decision_pending" => Some(Self::SchemaDecisionPending),
            "other" => Some(Self::Other),
            "permission_missing" => Some(Self::PermissionMissing),
            "rate_limited" => Some(Self::RateLimited),
            "not_signed_in" => Some(Self::NotSignedIn),
            "tls_failed" => Some(Self::TlsFailed),
            _ => None,
        }
    }

    /// The fixed sentence for this class, shared by the run log line and the
    /// load-failure alert (`SRC-47`, QA `LH-SRC-7-51`): our words for the
    /// class, never the source's own error text (SEC-11).
    #[must_use]
    pub const fn phrase(self) -> &'static str {
        match self {
            Self::Unreachable => "the source could not be reached",
            Self::Timeout => "the source did not answer in time",
            Self::SourceBusy => "the source was busy or returned a server error",
            Self::ApiUnreachable => "the product's API could not be reached",
            Self::SignInRefused => "the source refused the sign-in",
            Self::AddressRefused => "the address is refused",
            Self::Unsupported => "this source type or load mode is not supported",
            Self::SettingRejected => "a setting was rejected",
            Self::SchemaDecisionPending => "the table waits for a schema decision",
            Self::Other => "the failure is not classified",
            Self::PermissionMissing => "the account lacks a permission at the source",
            Self::RateLimited => "the source limited the rate of requests",
            Self::NotSignedIn => "the connector is not signed in",
            Self::TlsFailed => "the source's certificate could not be verified",
        }
    }
}

/// A line the orchestrator may add to a run's log besides attempts
/// (`POST .../log`): a closed list, each rendered here from a table name and
/// a count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogEvent {
    /// A table was held back for a schema decision (needs a table).
    SchemaDecisionPending,
    /// Columns were left out of a table's load (needs a table and a count).
    ColumnsLeftOut,
    /// A report of this run could not be sent, so the record has a gap
    /// (`SRC-11` task 6: the record shows the gap honestly).
    ReportGap,
}

impl LogEvent {
    const fn as_str(self) -> &'static str {
        match self {
            Self::SchemaDecisionPending => "schema_decision_pending",
            Self::ColumnsLeftOut => "columns_left_out",
            Self::ReportGap => "report_gap",
        }
    }
}

/// A table name as it goes into a log line: control characters dropped, so a
/// name can never break a line of the text download in two.
fn clean(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

/// A wait in the words of the log: whole minutes from one minute up,
/// seconds below.
fn wait_phrase(seconds: i32) -> String {
    if seconds >= 60 && seconds % 60 == 0 {
        format!("{} min", seconds / 60)
    } else {
        format!("{seconds} s")
    }
}

/// A run's limit in the words of the log: whole hours (`6 h`), else whole
/// minutes (`90 min`), else seconds (`45 s`).
fn limit_phrase(seconds: i64) -> String {
    if seconds >= 3600 && seconds % 3600 == 0 {
        format!("{} h", seconds / 3600)
    } else if seconds >= 60 && seconds % 60 == 0 {
        format!("{} min", seconds / 60)
    } else {
        format!("{seconds} s")
    }
}

/// The table as an attempt's log line names it: the source object alone, or
/// `object into target` when the report names a Bronze table (`SRC-70`,
/// `LH-SRC-10-51`), so the lines of one object's several targets differ.
fn table_label(table: &str, target: &str) -> String {
    if target.is_empty() {
        table.to_owned()
    } else {
        format!("{table} into {target}")
    }
}

async fn insert_line(
    conn: &mut sqlx::PgConnection,
    run_id: &str,
    at: OffsetDateTime,
    event: &str,
    table: Option<&str>,
    attempt: Option<i32>,
    line: &str,
) -> Result<(), StoreError> {
    sqlx::query(
        "INSERT INTO connector_run_log (run_id, at, event, table_name, attempt, line) \
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(run_id)
    .bind(at)
    .bind(event)
    .bind(table)
    .bind(attempt)
    .bind(line)
    .execute(conn)
    .await?;
    Ok(())
}

/// Lock the run row and check it belongs to `connector_id`. A run of another
/// connector is `NotFound`, the answer an unknown run gets.
async fn lock_run(
    conn: &mut sqlx::PgConnection,
    connector_id: &str,
    run_id: &str,
) -> Result<(), StoreError> {
    let owner: Option<(String,)> =
        sqlx::query_as("SELECT connector_id FROM connector_run WHERE run_id = $1 FOR UPDATE")
            .bind(run_id)
            .fetch_optional(conn)
            .await?;
    match owner {
        Some((owner,)) if owner == connector_id => Ok(()),
        _ => Err(StoreError::NotFound),
    }
}

/// Record that a run started (`SRC-11` decision D7) and write its first log
/// line. A second report of the same run changes nothing and returns
/// `false`.
///
/// `table` is the one source object a `refresh` or `clear` run is about
/// (`SRC-11` review 1 BLOCKER 2: the run list names it, `SRC-10` decision 5);
/// `None` for every other run. A table on any other trigger is
/// [`StoreError::Validation`].
///
/// # Errors
///
/// [`StoreError::Validation`] for a table on a run that is not a refresh or a
/// clear, [`StoreError::Conflict`] when `run_id` already belongs to another
/// connector, [`StoreError::ForeignKeyViolation`] when `connector_id` names
/// no connector, [`StoreError::Database`] otherwise.
pub async fn start_run(
    pool: &PgPool,
    connector_id: &str,
    run_id: &str,
    trigger: RunTrigger,
    table: Option<&str>,
    at: OffsetDateTime,
) -> Result<bool, StoreError> {
    let table = table.map(clean);
    if table.is_some() && !matches!(trigger, RunTrigger::Refresh | RunTrigger::Clear) {
        return Err(StoreError::Validation(
            "only a refresh or a clear names a table".to_owned(),
        ));
    }
    let mut tx = pool.begin().await?;
    let inserted: Option<(String,)> = sqlx::query_as(
        "INSERT INTO connector_run (run_id, connector_id, trigger_kind, table_name, started_at) \
         VALUES ($1, $2, $3, $4, $5) ON CONFLICT (run_id) DO NOTHING RETURNING run_id",
    )
    .bind(run_id)
    .bind(connector_id)
    .bind(trigger.as_str())
    .bind(table.as_deref())
    .bind(at)
    .fetch_optional(&mut *tx)
    .await?;
    if inserted.is_none() {
        let owner: Option<(String,)> =
            sqlx::query_as("SELECT connector_id FROM connector_run WHERE run_id = $1")
                .bind(run_id)
                .fetch_optional(&mut *tx)
                .await?;
        return match owner {
            Some((owner,)) if owner == connector_id => Ok(false),
            _ => Err(StoreError::Conflict),
        };
    }
    insert_line(
        &mut tx,
        run_id,
        at,
        "run_started",
        None,
        None,
        &format!("run started by {}", trigger.phrase()),
    )
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// One attempt at one table, as the orchestrator reports it when the attempt
/// ends.
#[derive(Debug, Clone)]
pub struct AttemptReport<'a> {
    /// The source object's name.
    pub table: &'a str,
    /// The Bronze table the attempt loaded; `""` when the orchestrator did
    /// not say (an older one, or a path with no target). `SRC-70`
    /// (`LH-SRC-10-51`): one object can load several Bronze tables, and each
    /// is its own attempt with its own log line and rows.
    pub target: &'a str,
    /// 1 for the first attempt.
    pub attempt: i32,
    /// When the attempt started.
    pub started_at: OffsetDateTime,
    /// When it ended.
    pub ended_at: OffsetDateTime,
    /// Rows it loaded (0 for a failure).
    pub rows: i64,
    /// `None` for a success, the failure's class otherwise.
    pub error_class: Option<ErrorClass>,
    /// Seconds the orchestrator waits before the next attempt; only for a
    /// failure that will be retried.
    pub wait_seconds: Option<i32>,
}

/// Record one attempt, write its log lines (the attempt, and the wait before
/// the next one) and bring the run's totals up to date (`attempts`, and
/// `rows_loaded` as the rows of the attempts that succeeded, over every
/// target). Returns `false` when this `(run, table, target, attempt)` was
/// already recorded: the first report wins and a repeat writes nothing.
///
/// # Errors
///
/// [`StoreError::NotFound`] when the run is unknown or belongs to another
/// connector, [`StoreError::Validation`] when the report contradicts itself
/// (a wait on a success, a negative number, an attempt below 1),
/// [`StoreError::Database`] otherwise. A failed attempt's rows are stored as
/// sent and never counted in the run's total.
pub async fn record_attempt(
    pool: &PgPool,
    connector_id: &str,
    run_id: &str,
    report: &AttemptReport<'_>,
) -> Result<bool, StoreError> {
    if report.attempt < 1
        || report.rows < 0
        || report.wait_seconds.is_some_and(|w| w < 0)
        || (report.error_class.is_none() && report.wait_seconds.is_some())
    {
        return Err(StoreError::Validation(
            "the attempt report contradicts itself".to_owned(),
        ));
    }
    let mut tx = pool.begin().await?;
    lock_run(&mut tx, connector_id, run_id).await?;
    let table = clean(report.table);
    let target = clean(report.target);
    let result = if report.error_class.is_none() {
        "succeeded"
    } else {
        "failed"
    };
    let inserted = sqlx::query(
        "INSERT INTO connector_run_attempt \
           (run_id, table_name, target, attempt, started_at, ended_at, rows_loaded, result, \
            error_class, wait_seconds) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
         ON CONFLICT (run_id, table_name, target, attempt) DO NOTHING",
    )
    .bind(run_id)
    .bind(&table)
    .bind(&target)
    .bind(report.attempt)
    .bind(report.started_at)
    .bind(report.ended_at)
    .bind(report.rows)
    .bind(result)
    .bind(report.error_class.map(ErrorClass::as_str))
    .bind(report.wait_seconds)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if inserted == 0 {
        tx.commit().await?;
        return Ok(false);
    }
    let label = table_label(&table, &target);
    let seconds = (report.ended_at - report.started_at).whole_seconds().max(0);
    let line = match report.error_class {
        None => format!(
            "table {label}, attempt {}: loaded {} rows in {seconds} s",
            report.attempt, report.rows
        ),
        Some(class) => format!(
            "table {label}, attempt {}: failed, {}",
            report.attempt,
            class.phrase()
        ),
    };
    insert_line(
        &mut tx,
        run_id,
        report.ended_at,
        "attempt",
        Some(&table),
        Some(report.attempt),
        &line,
    )
    .await?;
    if let Some(wait) = report.wait_seconds {
        insert_line(
            &mut tx,
            run_id,
            report.ended_at,
            "retry_wait",
            Some(&table),
            Some(report.attempt),
            &format!("table {label}: next attempt in {}", wait_phrase(wait)),
        )
        .await?;
    }
    sqlx::query(
        "UPDATE connector_run SET \
           attempts = (SELECT count(*)::int FROM connector_run_attempt WHERE run_id = $1), \
           rows_loaded = (SELECT COALESCE(SUM(rows_loaded), 0)::bigint \
                          FROM connector_run_attempt \
                          WHERE run_id = $1 AND result = 'succeeded') \
         WHERE run_id = $1",
    )
    .bind(run_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// Add one of the closed [`LogEvent`] lines to a run's log.
///
/// # Errors
///
/// [`StoreError::NotFound`] when the run is unknown or belongs to another
/// connector, [`StoreError::Validation`] when the event needs a table or a
/// count and has none, [`StoreError::Database`] otherwise.
pub async fn add_log_line(
    pool: &PgPool,
    connector_id: &str,
    run_id: &str,
    event: LogEvent,
    table: Option<&str>,
    count: Option<i32>,
    at: OffsetDateTime,
) -> Result<(), StoreError> {
    let table = table.map(clean);
    let line = match (event, table.as_deref(), count) {
        (LogEvent::SchemaDecisionPending, Some(t), _) => {
            format!("table {t}: held back, it waits for a schema decision")
        }
        (LogEvent::ColumnsLeftOut, Some(t), Some(n)) if n >= 0 => {
            format!("table {t}: {n} columns left out of this load")
        }
        (LogEvent::ReportGap, _, _) => {
            "a report of this run could not be sent; this log may be incomplete".to_owned()
        }
        _ => {
            return Err(StoreError::Validation(
                "the log line needs a table and, for left-out columns, a count".to_owned(),
            ));
        }
    };
    let mut tx = pool.begin().await?;
    lock_run(&mut tx, connector_id, run_id).await?;
    insert_line(
        &mut tx,
        run_id,
        at,
        event.as_str(),
        table.as_deref(),
        None,
        &line,
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Record how a run ended (`SRC-11` decisions D5, D7, D13) and write the
/// last log line. Recorded once: a run that already has an end keeps it and
/// the call returns `false`.
///
/// # Errors
///
/// [`StoreError::NotFound`] when the run is unknown or belongs to another
/// connector, [`StoreError::Validation`] for [`RunStatus::Running`] (that is
/// not an end), [`StoreError::Database`] otherwise.
pub async fn end_run(
    pool: &PgPool,
    connector_id: &str,
    run_id: &str,
    status: RunStatus,
    reason: EndReason,
    at: OffsetDateTime,
) -> Result<bool, StoreError> {
    let line = format!("run ended: {}, {}", status.as_str(), reason.phrase());
    end_run_with_line(pool, connector_id, run_id, status, reason, at, &line).await
}

/// [`end_run`] with the caller's own last log line: the time limit says how
/// long the run went (`end_timed_out_run`), every other end keeps the fixed
/// phrase of its reason.
///
/// # Errors
///
/// [`StoreError::NotFound`] when the run is unknown or belongs to another
/// connector, [`StoreError::Validation`] for [`RunStatus::Running`] (that is
/// not an end), [`StoreError::Database`] otherwise.
async fn end_run_with_line(
    pool: &PgPool,
    connector_id: &str,
    run_id: &str,
    status: RunStatus,
    reason: EndReason,
    at: OffsetDateTime,
    line: &str,
) -> Result<bool, StoreError> {
    if status == RunStatus::Running {
        return Err(StoreError::Validation(
            "a run cannot end as running".to_owned(),
        ));
    }
    let mut tx = pool.begin().await?;
    lock_run(&mut tx, connector_id, run_id).await?;
    let ended = sqlx::query(
        "UPDATE connector_run SET status = $2, ended_at = $3, end_reason = $4 \
         WHERE run_id = $1 AND status = 'running'",
    )
    .bind(run_id)
    .bind(status.as_str())
    .bind(at)
    .bind(reason.as_str())
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if ended == 0 {
        tx.commit().await?;
        return Ok(false);
    }
    insert_line(&mut tx, run_id, at, "run_ended", None, None, line).await?;
    tx.commit().await?;
    Ok(true)
}

/// End a run that outlived its limit as failed with `timed_out`, and say the
/// limit in its last log line (`SRC-39` decisions D10, D11; QA `TC-1702`).
///
/// A run with no record, or one of another connector, is left alone and
/// answers `false` (nothing is invented, as [`settle_run`]); a run that
/// already ended keeps its own end and answers `false`.
///
/// # Errors
///
/// [`StoreError::Database`] on a failed statement.
pub async fn end_timed_out_run(
    pool: &PgPool,
    connector_id: &str,
    run_id: &str,
    limit_seconds: i64,
    at: OffsetDateTime,
) -> Result<bool, StoreError> {
    let line = format!(
        "run ended: {}, the run did not finish in {} and was stopped",
        RunStatus::Failed.as_str(),
        limit_phrase(limit_seconds)
    );
    match end_run_with_line(
        pool,
        connector_id,
        run_id,
        RunStatus::Failed,
        EndReason::TimedOut,
        at,
        &line,
    )
    .await
    {
        Ok(ended) => Ok(ended),
        Err(StoreError::NotFound) => Ok(false),
        Err(err) => Err(err),
    }
}

/// Settle a run that is still `running` from the orchestrator's own final
/// status, as the run sensor confirmed it: a run that was killed, or an
/// orchestrator that could not send its end report, would otherwise stay
/// `running` for good. A run with no record (an orchestrator that does not
/// report yet) and a run that already ended are left alone: nothing is
/// invented for them.
///
/// A success stays `succeeded`/`completed` when a table was held for a schema
/// decision (the other tables loaded, and the hold is the policy working), but
/// its last line says how many were held instead of "all tables were
/// processed" (`SRC-75` D1, QA `TC-1698`, `LH-SRC-3-09`).
///
/// A failure is `table_failed` only when the run reported an attempt that
/// failed with no wait announced, which is a table's final failure; a held
/// table is not one (`SRC-75` D3). Without one the orchestrator stopped the
/// run, not a table, so the reason is `other` and the last line says what is
/// known: a table was waiting for its next attempt, or nothing failed
/// (`SRC-73`, QA `LH-SRC-6-53`; the same honesty as [`settle_cancelled_run`]).
/// The status stays `failed`.
///
/// The attempts are read just before the end is written, not under the run's
/// lock: Dagster has already reported the run as ended, so no attempt of it
/// is still expected. A late one changes only which line is written, never
/// the status.
///
/// # Errors
///
/// [`StoreError::Database`] on a failed statement.
pub async fn settle_run(
    pool: &PgPool,
    connector_id: &str,
    run_id: &str,
    succeeded: bool,
    at: OffsetDateTime,
) -> Result<(), StoreError> {
    let (status, reason, line) = if succeeded {
        let line = succeeded_end_line(pool, run_id).await?;
        (RunStatus::Succeeded, EndReason::Completed, line)
    } else {
        let (reason, line) = failed_end(pool, run_id).await?;
        (RunStatus::Failed, reason, line)
    };
    match end_run_with_line(pool, connector_id, run_id, status, reason, at, &line).await {
        Ok(_) | Err(StoreError::NotFound) => Ok(()),
        Err(err) => Err(err),
    }
}

/// The last line of a run that succeeded (`SRC-75` D1): the fixed phrase of
/// `completed`, or the number of tables whose last attempt was held for a
/// schema decision. A held table's step succeeds on purpose (`SRC-8` D7), so
/// the orchestrator's success alone does not mean every table loaded.
///
/// # Errors
///
/// [`StoreError::Database`] on a failed statement.
async fn succeeded_end_line(pool: &PgPool, run_id: &str) -> Result<String, StoreError> {
    // The count the run list shows (`RUN_COLUMNS`), so the last line and the
    // console's label can never disagree. A run with no record counts none.
    let sql = format!("SELECT {RUN_COLUMNS} FROM connector_run WHERE run_id = $1");
    // safe: only the constant `RUN_COLUMNS` is formatted in; values are bound.
    let row: Option<RunRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(run_id)
        .fetch_optional(pool)
        .await?;
    let held = row.map_or(0, |row| row.held_tables);
    let detail = match held {
        0 => EndReason::Completed.phrase().to_owned(),
        1 => "1 table held for a schema decision".to_owned(),
        n => format!("{n} tables held for a schema decision"),
    };
    let status = RunStatus::Succeeded.as_str();
    Ok(format!("run ended: {status}, {detail}"))
}

/// The reason and last line of a run that failed: `table_failed` when a
/// table failed for good, otherwise `other` with what is known (`SRC-73`).
/// A held table is not a failure of the table (`SRC-75` D3): its attempt is
/// stored as failed with `schema_decision_pending` and no wait, so the final
/// failure check leaves that class out.
///
/// # Errors
///
/// [`StoreError::Database`] on a failed statement.
async fn failed_end(pool: &PgPool, run_id: &str) -> Result<(EndReason, String), StoreError> {
    // Both flags in one statement: a final failure (retries used up or a
    // class that is never retried), and a failed attempt that announced a
    // wait with no later attempt of the same table and target.
    let (final_failure, waiting): (bool, bool) = sqlx::query_as(
        "SELECT \
           EXISTS (SELECT 1 FROM connector_run_attempt a \
                    WHERE a.run_id = $1 AND a.result = 'failed' \
                      AND a.wait_seconds IS NULL \
                      AND a.error_class IS DISTINCT FROM $2), \
           EXISTS (SELECT 1 FROM connector_run_attempt a \
                    WHERE a.run_id = $1 AND a.result = 'failed' \
                      AND a.wait_seconds IS NOT NULL \
                      AND NOT EXISTS (SELECT 1 FROM connector_run_attempt b \
                                       WHERE b.run_id = a.run_id \
                                         AND b.table_name = a.table_name \
                                         AND b.target = a.target \
                                         AND b.attempt > a.attempt))",
    )
    .bind(run_id)
    .bind(ErrorClass::SchemaDecisionPending.as_str())
    .fetch_one(pool)
    .await?;
    if final_failure {
        return Ok((
            EndReason::TableFailed,
            format!(
                "run ended: {}, {}",
                RunStatus::Failed.as_str(),
                EndReason::TableFailed.phrase()
            ),
        ));
    }
    let detail = if waiting {
        STOPPED_WAITING_PHRASE
    } else {
        STOPPED_UNFINISHED_PHRASE
    };
    Ok((
        EndReason::Other,
        format!("run ended: {}, {detail}", RunStatus::Failed.as_str()),
    ))
}

/// Settle a run that is still `running` and that the orchestrator ended as
/// cancelled before the run's limit (`SRC-43` (#485 review, round 2 (R2))). The record has no word for
/// cancelled, so it is `failed` with the reason `other` — never
/// `table_failed`, which would invent a cause. A run with no record and a
/// run that already ended are left alone, as [`settle_run`].
///
/// # Errors
///
/// [`StoreError::Database`] on a failed statement.
pub async fn settle_cancelled_run(
    pool: &PgPool,
    connector_id: &str,
    run_id: &str,
    at: OffsetDateTime,
) -> Result<(), StoreError> {
    match end_run(
        pool,
        connector_id,
        run_id,
        RunStatus::Failed,
        EndReason::Other,
        at,
    )
    .await
    {
        Ok(_) | Err(StoreError::NotFound) => Ok(()),
        Err(err) => Err(err),
    }
}

/// The recorded status of a run of this connector, `None` when there is no
/// record. The run sensor reads it to leave a `paused` run out of the
/// connector's failure streak (`SRC-11` decision D13).
///
/// # Errors
///
/// [`StoreError::Database`] on a failed statement.
pub async fn run_status(
    pool: &PgPool,
    connector_id: &str,
    run_id: &str,
) -> Result<Option<String>, StoreError> {
    Ok(sqlx::query_scalar::<_, String>(
        "SELECT status FROM connector_run WHERE run_id = $1 AND connector_id = $2",
    )
    .bind(run_id)
    .bind(connector_id)
    .fetch_optional(pool)
    .await?)
}

#[derive(FromRow)]
struct RunRow {
    run_id: String,
    trigger_kind: String,
    table_name: Option<String>,
    status: String,
    started_at: OffsetDateTime,
    ended_at: Option<OffsetDateTime>,
    rows_loaded: i64,
    attempts: i32,
    end_reason: Option<String>,
    held_tables: i64,
}

/// The run's columns, and `held_tables`: how many of its tables' last attempt
/// was held for a schema decision (`SRC-75` D2), counted as
/// [`succeeded_end_line`] counts them. The run list only has the run rows, so
/// the console cannot tell a held table from its attempts without this.
const RUN_COLUMNS: &str = "run_id, trigger_kind, table_name, status, started_at, ended_at, \
     rows_loaded, attempts, end_reason, \
     (SELECT count(*) FROM connector_run_attempt a \
       WHERE a.run_id = connector_run.run_id \
         AND a.error_class = 'schema_decision_pending' \
         AND NOT EXISTS (SELECT 1 FROM connector_run_attempt b \
                          WHERE b.run_id = a.run_id \
                            AND b.table_name = a.table_name \
                            AND b.target = a.target \
                            AND b.attempt > a.attempt)) AS held_tables";

/// One run in the history (`SRC-11` decision D7). Mirrors the console's
/// `ConnectorRun`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunSummary {
    /// The orchestrator's run id.
    pub run_id: String,
    /// `schedule`, `user`, `refresh`, `clear` or `other`.
    pub trigger: String,
    /// The one table a `refresh` or `clear` run is about; `null` for any other
    /// run and for a run recorded before it was kept (`SRC-11` review 1
    /// BLOCKER 2).
    pub table: Option<String>,
    /// `running`, `succeeded`, `failed` or `paused`.
    pub status: String,
    /// When the run started.
    pub started_at: IsoTime,
    /// When it ended; `null` while it runs.
    pub ended_at: Option<IsoTime>,
    /// Whole seconds from start to end; `null` while it runs.
    pub duration_seconds: Option<i64>,
    /// Rows loaded by the attempts that succeeded.
    pub rows_loaded: i64,
    /// Attempts made, over all tables.
    pub attempts: i32,
    /// Why the run ended, one of the fixed words; `null` while it runs.
    pub end_reason: Option<String>,
    /// Tables whose last attempt was held for a schema decision (`SRC-75`
    /// D2). A run that ended `completed` with held tables loaded every other
    /// table, not every table; the console says so.
    pub held_tables: i64,
}

impl From<RunRow> for RunSummary {
    fn from(row: RunRow) -> Self {
        Self {
            run_id: row.run_id,
            trigger: row.trigger_kind,
            table: row.table_name,
            status: row.status,
            duration_seconds: row
                .ended_at
                .map(|end| (end - row.started_at).whole_seconds()),
            started_at: row.started_at.into(),
            ended_at: row.ended_at.map(IsoTime::from),
            rows_loaded: row.rows_loaded,
            attempts: row.attempts,
            end_reason: row.end_reason,
            held_tables: row.held_tables,
        }
    }
}

/// The connector's newest runs, newest first, at most `limit`. Exact for any
/// number of connectors: the rows are the product's own, keyed by connector.
///
/// # Errors
///
/// [`StoreError::Database`] if the query fails.
pub async fn list_runs(
    pool: &PgPool,
    connector_id: &str,
    limit: i64,
) -> Result<Vec<RunSummary>, StoreError> {
    let sql = format!(
        "SELECT {RUN_COLUMNS} FROM connector_run WHERE connector_id = $1 \
         ORDER BY started_at DESC, run_id DESC LIMIT $2"
    );
    // safe: only the constant `RUN_COLUMNS` is formatted in; values are bound.
    let rows: Vec<RunRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(connector_id)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(RunSummary::from).collect())
}

/// One attempt of a run's log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttemptRecord {
    /// The source object's name.
    pub table: String,
    /// The Bronze table the attempt loaded; empty for a report that named
    /// none (`SRC-70`).
    pub target: String,
    /// 1 for the first attempt.
    pub attempt: i32,
    /// When it started.
    pub started_at: IsoTime,
    /// When it ended.
    pub ended_at: IsoTime,
    /// Rows it loaded.
    pub rows_loaded: i64,
    /// `succeeded` or `failed`.
    pub result: String,
    /// One of [`ErrorClass`]'s words, only for a failure.
    pub error_class: Option<String>,
    /// Seconds waited before the next attempt, when there was one.
    pub wait_seconds: Option<i32>,
}

#[derive(FromRow)]
struct AttemptRow {
    table_name: String,
    target: String,
    attempt: i32,
    started_at: OffsetDateTime,
    ended_at: OffsetDateTime,
    rows_loaded: i64,
    result: String,
    error_class: Option<String>,
    wait_seconds: Option<i32>,
}

/// One line of a run's log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogLine {
    /// When it happened.
    pub at: IsoTime,
    /// `run_started`, `attempt`, `retry_wait`, `schema_decision_pending`,
    /// `columns_left_out`, `report_gap` or `run_ended`.
    pub event: String,
    /// The table, when the line is about one.
    pub table: Option<String>,
    /// The attempt number, when the line is about one.
    pub attempt: Option<i32>,
    /// The line, in the product's own words.
    pub text: String,
}

#[derive(FromRow)]
struct LineRow {
    at: OffsetDateTime,
    event: String,
    table_name: Option<String>,
    attempt: Option<i32>,
    line: String,
}

/// A run with its attempts and log lines (`GET .../runs/{runId}/log`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunLog {
    /// The run.
    pub run: RunSummary,
    /// Its attempts, by table, target then attempt.
    pub attempts: Vec<AttemptRecord>,
    /// Its lines, in the order they were written.
    pub lines: Vec<LogLine>,
}

impl RunLog {
    /// The log as the text file the console offers to download: a heading
    /// line, then one line per log line, the same lines the screen shows
    /// (`SRC-11` decision D5).
    #[must_use]
    pub fn to_text(&self) -> String {
        let mut out = format!(
            "run {} ({}), {}\n",
            self.run.run_id, self.run.trigger, self.run.status
        );
        for line in &self.lines {
            out.push_str(line.at.as_str());
            out.push_str("  ");
            out.push_str(&line.text);
            out.push('\n');
        }
        out
    }
}

/// A run of `connector_id` with its attempts and lines; `None` when the run
/// is unknown or belongs to another connector. Lines older than the
/// retention window are gone (see [`purge_older_than`]).
///
/// # Errors
///
/// [`StoreError::Database`] if a query fails.
pub async fn get_run_log(
    pool: &PgPool,
    connector_id: &str,
    run_id: &str,
) -> Result<Option<RunLog>, StoreError> {
    let sql =
        format!("SELECT {RUN_COLUMNS} FROM connector_run WHERE run_id = $1 AND connector_id = $2");
    // safe: only the constant `RUN_COLUMNS` is formatted in; values are bound.
    let run: Option<RunRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(run_id)
        .bind(connector_id)
        .fetch_optional(pool)
        .await?;
    let Some(run) = run else {
        return Ok(None);
    };
    let attempts: Vec<AttemptRow> = sqlx::query_as(
        "SELECT table_name, target, attempt, started_at, ended_at, rows_loaded, result, \
                error_class, wait_seconds \
         FROM connector_run_attempt WHERE run_id = $1 \
         ORDER BY table_name, target, attempt",
    )
    .bind(run_id)
    .fetch_all(pool)
    .await?;
    let lines: Vec<LineRow> = sqlx::query_as(
        "SELECT at, event, table_name, attempt, line FROM connector_run_log \
         WHERE run_id = $1 ORDER BY id",
    )
    .bind(run_id)
    .fetch_all(pool)
    .await?;
    Ok(Some(RunLog {
        run: run.into(),
        attempts: attempts
            .into_iter()
            .map(|a| AttemptRecord {
                table: a.table_name,
                target: a.target,
                attempt: a.attempt,
                started_at: a.started_at.into(),
                ended_at: a.ended_at.into(),
                rows_loaded: a.rows_loaded,
                result: a.result,
                error_class: a.error_class,
                wait_seconds: a.wait_seconds,
            })
            .collect(),
        lines: lines
            .into_iter()
            .map(|l| LogLine {
                at: l.at.into(),
                event: l.event,
                table: l.table_name,
                attempt: l.attempt,
                text: l.line,
            })
            .collect(),
    }))
}

/// The class of a run's latest failed attempt (`SRC-47`, QA `LH-SRC-7-51`):
/// a failure that will not be retried (`wait_seconds` is null) outranks one
/// that announced a retry wait, and within each group the attempt that ended
/// last wins, so a retry's last class is the run's class. `None` when the
/// run has no failed attempt recorded (an older orchestrator, or a run
/// stopped before its first attempt report) or the stored word is not a
/// class [`ErrorClass::parse`] knows; the caller then says so honestly
/// instead of inventing a cause.
///
/// # Errors
///
/// [`StoreError::Database`] if the query fails.
pub async fn latest_failure_class(
    pool: &PgPool,
    run_id: &str,
) -> Result<Option<ErrorClass>, StoreError> {
    let row: Option<(String,)> = sqlx::query_as(
        "SELECT error_class FROM connector_run_attempt \
         WHERE run_id = $1 AND result = 'failed' AND error_class IS NOT NULL \
         ORDER BY wait_seconds IS NULL DESC, ended_at DESC, table_name ASC, attempt DESC \
         LIMIT 1",
    )
    .bind(run_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.and_then(|(word,)| ErrorClass::parse(&word)))
}

/// What [`purge_older_than`] removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Purged {
    /// Log lines removed.
    pub lines: u64,
    /// Attempts removed.
    pub attempts: u64,
}

/// Remove the log lines and the attempts older than `cutoff` (`SRC-11`
/// decision D6). The run rows, with their totals, and every per-table result
/// elsewhere are kept. A line is judged by its own time, an attempt by its
/// start.
///
/// # Errors
///
/// [`StoreError::Database`] if a statement fails (the first may already have
/// run; the next daily pass removes the rest).
pub async fn purge_older_than(pool: &PgPool, cutoff: OffsetDateTime) -> Result<Purged, StoreError> {
    let lines = sqlx::query("DELETE FROM connector_run_log WHERE at < $1")
        .bind(cutoff)
        .execute(pool)
        .await?
        .rows_affected();
    let attempts = sqlx::query("DELETE FROM connector_run_attempt WHERE started_at < $1")
        .bind(cutoff)
        .execute(pool)
        .await?
        .rows_affected();
    Ok(Purged { lines, attempts })
}
