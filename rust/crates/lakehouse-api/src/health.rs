//! Real service-health probes backing `GET /api/ops/services` and
//! `overview.services` (WS5, grand plan §7).
//!
//! # What changed from the grand plan's own claim
//!
//! §7 lists `bronze_meta.replication_slot.lag_seconds` as an
//! `observability.ingestLagSeconds` input; that column does not exist —
//! `replication_slot` carries only `wal_retained_bytes`/
//! `confirmed_flush_lag_bytes` (byte counts), and there is no honest
//! byte-to-seconds conversion without a measured write throughput. See
//! `docs/superpowers/plans/2026-09-11-ws5-platform-signals.md`'s honesty
//! check for the full correction — this module does not attempt that
//! conversion, and the WAL-slot signal instead feeds the alerts engine
//! directly through `serving.replication_slot_health`, unrelated to
//! anything in this file.
//!
//! # The six probes, and why exactly these six
//!
//! `ClickHouse`, `Dagster`, Lakekeeper, `RustFS`, `OpenFGA`, `Trino` — the
//! deployment's core stack plus the two services that are genuinely
//! optional per compose profile. Each `probe_<service>` fn is bounded by
//! [`PROBE_TIMEOUT`] so one dead dependency can never stall the others —
//! [`probe_all`] runs all six concurrently via `tokio::join!`.
//!
//! # Unconfigured is not unhealthy
//!
//! `OpenFGA`/`Trino` are only dialed when their base URL is configured
//! (`crate::config::Config::openfga_url`/`trino_health_url` — see that
//! module's config doc comments for why `Trino` needs a second,
//! `None`-able field distinct from the always-defaulted query-engine
//! `trino_url`). Unconfigured reports [`ServiceHealth::checked`] `false`
//! and [`ServiceHealth::health_label`] `"unknown"`, never `"unhealthy"` —
//! see [`unknown`]'s doc comment. `RustFS`'s two credential refs are the
//! same story: unset means "never dialed," not "dialed and failed."
//!
//! # `bi-only` installations probe only ONE engine (`BI-44`)
//!
//! A `bi-only` installation does not deploy `RustFS`, Lakekeeper,
//! `OpenFGA`, `Dagster` or the unused engine. Reporting those as unhealthy
//! would invent an outage for services that were never meant to exist, so
//! [`probe_all`] builds their rows with [`unknown`] — `checked: false`,
//! label `"unknown"` — and dials only the chosen engine. The full stack's
//! six probes are untouched.
//!
//! # The 15 s cache
//!
//! [`cached_probe_all`] never serves a result whose own `checked_at` is
//! more than [`CACHE_WINDOW`] old — every read compares against the
//! current time, there is no background refresh timer that could drift.
//! The cache itself lives in `crate::state::AppState::health_cache`; this
//! module only owns the type and the comparison logic.

use std::sync::Arc;
use std::time::{Duration, Instant};

use lakehouse_clickhouse::{ChClient, ChError};
use lakehouse_dagster::{DgClient, DgError, LocationLoadResult, OrchestratorStatus};
use lakehouse_store::PgPool;
use object_store::ObjectStore;
use serde::Serialize;
use time::OffsetDateTime;

use crate::config::Config;
use crate::connector_probe::classify_object_store_error;
use crate::rustfs_client::{self, RustfsClientError};
use crate::state::AppState;

// The exact-match resolver now lives in `rustfs_client`, the one builder this
// probe shares with `upload_store` (T4 of the upload plan). This module's own
// tests still prove it, unchanged, and name it through here.
#[cfg(test)]
use crate::rustfs_client::ExactMatchSecretResolver;
#[cfg(test)]
use lakehouse_core::secret::{SecretError, SecretResolver};

/// Every probe in this module is bounded by this timeout, matching
/// `DgClient::is_alive`'s existing 3 s bound — one dead service must never
/// stall `probe_all`'s `tokio::join!`.
///
/// Also the bound [`crate::readiness`]'s readiness checks use: a readiness
/// route is polled (by `docker compose`'s health check, by an updater
/// waiting for a new version), so it must answer in about the same time as
/// this one. One bound, one place (AGENTS.md rule 4).
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// Grace and staleness threshold (seconds) for `Dagster` code-location
/// loading, required daemon heartbeats, and authored-pipeline drift (`OPS-42`).
const DAGSTER_STALE_SECS: i32 = 120;

/// Required `Dagster` daemon types checked by [`evaluate_dagster_health`]
/// (`OPS-42`). Checked in this fixed order so the reported reason is
/// deterministic when more than one daemon is missing or stale.
const REQUIRED_DAEMONS: &[&str] = &["SCHEDULER", "SENSOR", "QUEUED_RUN_COORDINATOR"];

/// One service's health, as this probe set can honestly report it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceHealth {
    /// Fixed, lowercase service id (`"clickhouse"`, `"dagster"`, …), used
    /// both in the JSON response and as this probe's row key.
    pub id: &'static str,
    /// Human-readable display name, e.g. `"ClickHouse (Hot analytical
    /// store)"`.
    pub name: &'static str,
    /// `true` only when a probe actually ran and reported healthy. `false` for
    /// unconfigured (unprobed), degraded, and unhealthy services — callers
    /// distinguish those states via [`Self::health_label`] or [`Self::checked`]
    /// and [`Self::degraded`], never by `ok` alone.
    pub ok: bool,
    /// `true` when a probe ran and found the service reachable but operating
    /// with reduced capability or lag (`OPS-42`, e.g. `Dagster` code location
    /// still loading past grace window or authored-pipeline drift).
    pub degraded: bool,
    /// `true` only when this service's URL was configured and a probe
    /// actually ran this request. `false` means "unknown" — no probe
    /// happened at all, not "probed and failed."
    pub checked: bool,
    /// Round-trip time of the probe request, when one ran. `None` for an
    /// unconfigured service.
    pub latency_ms: Option<i64>,
    /// The service's self-reported version string, when the probe's
    /// response carried one. `None` when unconfigured, unreachable, or the
    /// response didn't include a version field.
    pub version: Option<String>,
    /// ISO-8601 timestamp of when this probe last actually ran (or, for an
    /// unconfigured service, when this row was built).
    pub checked_at: String,
    /// A short, classified failure reason (never raw upstream error text —
    /// see [`classify_ch_error`]'s doc comment for why). `None` on healthy,
    /// degraded, or unconfigured rows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Fixed, classified explanation for a `degraded` or `unhealthy` service
    /// (`OPS-42`, never raw upstream error text). Surfaced on
    /// `GET /api/ops/services` and omitted when `None` (healthy or unknown).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl ServiceHealth {
    /// WS1's four-way `Health` vocabulary (`"healthy" | "degraded" |
    /// "unhealthy" | "unknown"`, `src/lib/status.ts:74`). `OPS-42` promotes
    /// `"degraded"` to a first-class state produced by the `Dagster`
    /// orchestrator probe.
    #[must_use]
    pub fn health_label(&self) -> &'static str {
        match (self.checked, self.degraded, self.ok) {
            (false, _, _) => "unknown",
            (true, true, _) => "degraded",
            (true, false, true) => "healthy",
            (true, false, false) => "unhealthy",
        }
    }
}

/// An unconfigured/unprobed service: `checked: false`, `ok: false` — see
/// [`ServiceHealth::health_label`], which maps this combination to
/// `"unknown"`, never `"unhealthy"`. This is the ONLY row an unconfigured
/// service ever produces — never a probe attempt, never a guessed health.
fn unknown(id: &'static str, name: &'static str, now: OffsetDateTime) -> ServiceHealth {
    ServiceHealth {
        id,
        name,
        ok: false,
        degraded: false,
        checked: false,
        latency_ms: None,
        version: None,
        checked_at: checked_at_iso(now),
        error: None,
        reason: None,
    }
}

/// A probed-and-failed service.
fn unhealthy(
    id: &'static str,
    name: &'static str,
    now: OffsetDateTime,
    latency_ms: Option<i64>,
    error: impl Into<String>,
) -> ServiceHealth {
    let reason = error.into();
    ServiceHealth {
        id,
        name,
        ok: false,
        degraded: false,
        checked: true,
        latency_ms,
        version: None,
        checked_at: checked_at_iso(now),
        error: Some(reason.clone()),
        reason: Some(reason),
    }
}

/// A probed service that is reachable but degraded (`OPS-42`).
fn degraded(
    id: &'static str,
    name: &'static str,
    now: OffsetDateTime,
    latency_ms: Option<i64>,
    version: Option<String>,
    reason: impl Into<String>,
) -> ServiceHealth {
    ServiceHealth {
        id,
        name,
        ok: false,
        degraded: true,
        checked: true,
        latency_ms,
        version,
        checked_at: checked_at_iso(now),
        error: None,
        reason: Some(reason.into()),
    }
}

/// A probed-and-succeeded service.
fn healthy(
    id: &'static str,
    name: &'static str,
    now: OffsetDateTime,
    latency_ms: Option<i64>,
    version: Option<String>,
) -> ServiceHealth {
    ServiceHealth {
        id,
        name,
        ok: true,
        degraded: false,
        checked: true,
        latency_ms,
        version,
        checked_at: checked_at_iso(now),
        error: None,
        reason: None,
    }
}

#[allow(
    clippy::cast_precision_loss,
    reason = "second-precision input to a millisecond-precision formatter, matching ops.rs's now_iso"
)]
fn checked_at_iso(now: OffsetDateTime) -> String {
    lakehouse_dagster::iso_from_unix_seconds(now.unix_timestamp() as f64)
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "a dial bounded by PROBE_TIMEOUT (3s) never approaches i64::MAX milliseconds"
)]
fn elapsed_millis(elapsed: Duration) -> i64 {
    elapsed.as_millis() as i64
}

/// Classify a [`ChError`] without ever calling `.to_string()`/`Display` on
/// the whole error: `ChError::Server(String)` carries `ClickHouse`'s raw
/// response body verbatim (see the module doc comment on that variant), so
/// passing it through would leak arbitrary server detail into a health
/// response nothing authenticates to read.
fn classify_ch_error(err: &ChError) -> String {
    match err {
        ChError::Transport(_) => "unreachable".to_owned(),
        ChError::Server(_) => "query failed".to_owned(),
        ChError::Cancelled => "timed out".to_owned(),
    }
}

/// Outcome of probing `Dagster`'s `/server_info` endpoint (`OPS-42`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum ServerInfoProbe {
    Reachable { version: Option<String> },
    UnexpectedStatus(u16),
    Unreachable,
    TimedOut,
}

/// Outcome of `DgClient::orchestrator_status` (`OPS-42`).
///
/// Carries only structured status or classified failure kinds — never raw
/// upstream GraphQL or `reqwest` error text (`AGENTS.md` principle 4 /
/// `SEC-11`).
#[derive(Debug, Clone, PartialEq)]
enum OrchestratorQueryProbe {
    Ok(OrchestratorStatus),
    UnexpectedStatus(u16),
    Unreachable,
    QueryFailed,
    TimedOut,
}

/// Pure verdict produced by [`evaluate_dagster_health`] (`OPS-42`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum DagsterVerdict {
    Healthy {
        version: Option<String>,
    },
    Degraded {
        version: Option<String>,
        reason: String,
    },
    Unhealthy {
        reason: String,
    },
}

#[allow(
    clippy::cast_precision_loss,
    reason = "Unix seconds in f64 have sub-microsecond precision for current epochs, matching Dagster's Float timestamps"
)]
fn unix_secs_f64(ts: OffsetDateTime) -> f64 {
    ts.unix_timestamp() as f64
}

/// Check every required `Dagster` daemon in [`REQUIRED_DAEMONS`] order and
/// return the first classified unhealthy reason if any heartbeat is missing or
/// older than [`DAGSTER_STALE_SECS`].
fn check_required_daemons(status: &OrchestratorStatus, now_unix: f64) -> Option<String> {
    let stale_limit_secs = f64::from(DAGSTER_STALE_SECS);
    for required_daemon in REQUIRED_DAEMONS {
        let heartbeat = status
            .daemons
            .iter()
            .find(|d| d.daemon_type == *required_daemon)
            .and_then(|d| d.last_heartbeat_time);
        match heartbeat {
            None => {
                return Some(format!(
                    "orchestrator daemon heartbeat missing ({required_daemon})"
                ));
            }
            Some(ts) if !ts.is_finite() || (now_unix - ts) > stale_limit_secs => {
                return Some(format!(
                    "orchestrator daemon heartbeat stale ({required_daemon})"
                ));
            }
            Some(_) => {}
        }
    }
    None
}

/// Return a classified degraded reason when `PostgreSQL` reports runnable
/// authored pipelines that are not yet loaded as `authored__*` jobs in
/// `Dagster` and the write grace window ([`DAGSTER_STALE_SECS`]) has elapsed.
fn check_authored_pipeline_drift(
    loaded_jobs: &[String],
    runnable_pipelines: Option<(usize, Option<OffsetDateTime>)>,
    now: OffsetDateTime,
) -> Option<String> {
    let (runnable_count, last_write_at) = runnable_pipelines?;
    if runnable_count == 0 {
        return None;
    }
    let loaded_authored = loaded_jobs
        .iter()
        .filter(|name| name.starts_with("authored__"))
        .count();
    if loaded_authored >= runnable_count {
        return None;
    }
    let past_grace = match last_write_at {
        Some(ts) => (now - ts) > time::Duration::seconds(i64::from(DAGSTER_STALE_SECS)),
        None => true,
    };
    past_grace
        .then(|| format!("authored pipelines not loaded ({loaded_authored} of {runnable_count})"))
}

/// Return a classified degraded reason when active target-lag pipelines exist
/// and the consolidated lag-check batch cycle (`BLD-24` D4a) is falling
/// behind:
///
/// - Latest recorded cycle reported `waiting_count > 0` (the per-call wall
///   clock budget expired before checking the entire fleet) →
///   `"lag checks behind: {waiting} waiting"`.
/// - Latest recorded cycle is missing or older than [`DAGSTER_STALE_SECS`]
///   (120 s) while active lag pipelines exist and the 120 s grace window after
///   `last_lag_write_at` has elapsed →
///   `"lag checks behind: {active_lag_count} waiting"`.
///
/// Every returned reason is a fixed classified string (never raw upstream
/// error text, `SEC-11`).
fn check_lag_check_behind(
    lag_health: Option<&lakehouse_store::pipelines::LagHealthSummary>,
    now: OffsetDateTime,
) -> Option<String> {
    let summary = lag_health?;
    if summary.active_lag_count == 0 {
        return None;
    }
    let stale_window = time::Duration::seconds(i64::from(DAGSTER_STALE_SECS));
    let past_grace = match summary.last_lag_write_at {
        Some(ts) => (now - ts) > stale_window,
        None => true,
    };
    if let Some(cycle) = summary.latest_cycle.as_ref() {
        if cycle.waiting_count > 0 {
            return Some(format!(
                "lag checks behind: {} waiting",
                cycle.waiting_count
            ));
        }
        if (now - cycle.finished_at) <= stale_window {
            return None;
        }
    }
    past_grace.then(|| format!("lag checks behind: {} waiting", summary.active_lag_count))
}

/// Pure health verdict for `Dagster` (`OPS-42`, extended by `BLD-24` D4a),
/// combining `/server_info` reachability, [`OrchestratorStatus`] (code-location
/// load status, required daemon heartbeats, loaded jobs), runnable authored
/// pipeline summary `(runnable_count, last_write_at)`, consolidated lag-check
/// cycle health, and the current timestamp `now`.
///
/// Rules:
/// - **Unhealthy** when `/server_info` fails or times out; GraphQL fails or
///   times out; the workspace failed to resolve, any code location failed to
///   load (`PythonError` / error typename), or `expected_location` is missing;
///   or any required daemon (`SCHEDULER`, `SENSOR`,
///   `QUEUED_RUN_COORDINATOR`) heartbeat is missing or older than 120 s.
/// - **Degraded** when the code location has been `LOADING` for > 120 s; or
///   when `N > 0` authored pipelines are runnable in `PostgreSQL` but fewer
///   than `N` `authored__*` jobs are loaded in `Dagster` and
///   `now - last_write_at > 120 s` (grace window after a recent write); or
///   when active target-lag pipelines exist and the latest batch lag-check
///   cycle reports `waiting > 0` or is stale past the 120 s grace window.
/// - **Healthy** otherwise.
///
/// Every returned `reason` is a fixed, classified string — never raw
/// upstream error text (`AGENTS.md` principle 4 / `SEC-11`).
fn evaluate_dagster_health(
    server_info: &ServerInfoProbe,
    orchestrator: &OrchestratorQueryProbe,
    expected_location: &str,
    runnable_pipelines: Option<(usize, Option<OffsetDateTime>)>,
    lag_health: Option<&lakehouse_store::pipelines::LagHealthSummary>,
    now: OffsetDateTime,
) -> DagsterVerdict {
    let version = match server_info {
        ServerInfoProbe::Reachable { version } => version.clone(),
        ServerInfoProbe::TimedOut => {
            return DagsterVerdict::Unhealthy {
                reason: "orchestrator probe timed out".to_owned(),
            };
        }
        ServerInfoProbe::Unreachable => {
            return DagsterVerdict::Unhealthy {
                reason: "unreachable".to_owned(),
            };
        }
        ServerInfoProbe::UnexpectedStatus(code) => {
            return DagsterVerdict::Unhealthy {
                reason: format!("unexpected response ({code})"),
            };
        }
    };

    let status = match orchestrator {
        OrchestratorQueryProbe::Ok(status) => status,
        OrchestratorQueryProbe::TimedOut => {
            return DagsterVerdict::Unhealthy {
                reason: "orchestrator probe timed out".to_owned(),
            };
        }
        OrchestratorQueryProbe::Unreachable => {
            return DagsterVerdict::Unhealthy {
                reason: "unreachable".to_owned(),
            };
        }
        OrchestratorQueryProbe::UnexpectedStatus(code) => {
            return DagsterVerdict::Unhealthy {
                reason: format!("unexpected response ({code})"),
            };
        }
        OrchestratorQueryProbe::QueryFailed => {
            return DagsterVerdict::Unhealthy {
                reason: "orchestrator query failed".to_owned(),
            };
        }
    };

    if !status.workspace_ok
        || status
            .locations
            .iter()
            .any(|loc| loc.load_result == Some(LocationLoadResult::Error))
    {
        return DagsterVerdict::Unhealthy {
            reason: "code location failed to load".to_owned(),
        };
    }

    let Some(expected) = status
        .locations
        .iter()
        .find(|loc| loc.name == expected_location)
    else {
        return DagsterVerdict::Unhealthy {
            reason: "code location missing".to_owned(),
        };
    };

    let is_loading = expected.load_status == "LOADING";
    if !is_loading && expected.load_result != Some(LocationLoadResult::Loaded) {
        return DagsterVerdict::Unhealthy {
            reason: "code location failed to load".to_owned(),
        };
    }

    let now_unix = unix_secs_f64(now);
    if let Some(reason) = check_required_daemons(status, now_unix) {
        return DagsterVerdict::Unhealthy { reason };
    }

    if is_loading
        && (!expected.updated_timestamp.is_finite()
            || (now_unix - expected.updated_timestamp) > f64::from(DAGSTER_STALE_SECS))
    {
        return DagsterVerdict::Degraded {
            version,
            reason: "code location still loading".to_owned(),
        };
    }

    if let Some(reason) =
        check_authored_pipeline_drift(&status.loaded_jobs, runnable_pipelines, now)
    {
        return DagsterVerdict::Degraded { version, reason };
    }

    if let Some(reason) = check_lag_check_behind(lag_health, now) {
        return DagsterVerdict::Degraded { version, reason };
    }

    DagsterVerdict::Healthy { version }
}

async fn probe_clickhouse(ch: &ChClient) -> ServiceHealth {
    let now = OffsetDateTime::now_utc();
    let started = Instant::now();
    let attempt = tokio::time::timeout(PROBE_TIMEOUT, ch.rows("SELECT version()", None)).await;
    let elapsed = elapsed_millis(started.elapsed());
    match attempt {
        Ok(Ok(rows)) => {
            let version = rows
                .first()
                .and_then(|r| r.get("version()"))
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            healthy(
                "clickhouse",
                "ClickHouse (Hot analytical store)",
                now,
                Some(elapsed),
                version,
            )
        }
        Ok(Err(err)) => unhealthy(
            "clickhouse",
            "ClickHouse (Hot analytical store)",
            now,
            Some(elapsed),
            classify_ch_error(&err),
        ),
        Err(_) => unhealthy(
            "clickhouse",
            "ClickHouse (Hot analytical store)",
            now,
            Some(elapsed),
            "timed out",
        ),
    }
}

async fn fetch_server_info(
    http: &reqwest::Client,
    url: &str,
    timeout: Duration,
) -> ServerInfoProbe {
    let attempt = tokio::time::timeout(timeout, async {
        let resp = http.get(url).send().await?;
        let status = resp.status();
        if !status.is_success() {
            return Ok::<_, reqwest::Error>(ServerInfoProbe::UnexpectedStatus(status.as_u16()));
        }
        let version = resp
            .json::<serde_json::Value>()
            .await
            .ok()
            .and_then(|body| {
                body.get("dagster_version")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
            });
        Ok(ServerInfoProbe::Reachable { version })
    })
    .await;
    match attempt {
        Ok(Ok(probe)) => probe,
        Ok(Err(err)) if err.is_timeout() => ServerInfoProbe::TimedOut,
        Ok(Err(_)) => ServerInfoProbe::Unreachable,
        Err(_) => ServerInfoProbe::TimedOut,
    }
}

async fn fetch_orchestrator_status(
    dagster: &DgClient,
    timeout: Duration,
) -> OrchestratorQueryProbe {
    match tokio::time::timeout(timeout, dagster.orchestrator_status_with_timeout(timeout)).await {
        Ok(Ok(status)) => OrchestratorQueryProbe::Ok(status),
        Ok(Err(DgError::Timeout(_))) | Err(_) => OrchestratorQueryProbe::TimedOut,
        Ok(Err(DgError::Transport(err))) if err.is_timeout() => OrchestratorQueryProbe::TimedOut,
        Ok(Err(DgError::Transport(_))) => OrchestratorQueryProbe::Unreachable,
        Ok(Err(DgError::Status(code))) => OrchestratorQueryProbe::UnexpectedStatus(code),
        Ok(Err(DgError::Server(_))) => OrchestratorQueryProbe::QueryFailed,
    }
}

async fn fetch_runnable_pipelines(
    pg: Option<&PgPool>,
    timeout: Duration,
) -> Option<(usize, Option<OffsetDateTime>)> {
    let pool = pg?;
    tokio::time::timeout(
        timeout,
        lakehouse_store::pipelines::runnable_pipeline_health_summary(pool),
    )
    .await
    .ok()
    .and_then(Result::ok)
}

async fn fetch_lag_health(
    pg: Option<&PgPool>,
    timeout: Duration,
) -> Option<lakehouse_store::pipelines::LagHealthSummary> {
    let pool = pg?;
    tokio::time::timeout(
        timeout,
        lakehouse_store::pipelines::lag_check_health_summary(pool),
    )
    .await
    .ok()
    .and_then(Result::ok)
}

/// Probe `Dagster` with an explicit timeout (`OPS-42`, extended by `BLD-24`
/// D4a). Runs `/server_info`, `DgClient::orchestrator_status_with_timeout`,
/// and (when configured) the runnable-pipeline and lag-check health summaries
/// concurrently so the whole probe stays bounded by `timeout`.
async fn probe_dagster_with_timeout(
    http: &reqwest::Client,
    server_info_url: &str,
    dagster: &DgClient,
    pg: Option<&PgPool>,
    timeout: Duration,
) -> ServiceHealth {
    let now = OffsetDateTime::now_utc();
    let started = Instant::now();
    let (server_info, orchestrator, runnable_pipelines, lag_health) = tokio::join!(
        fetch_server_info(http, server_info_url, timeout),
        fetch_orchestrator_status(dagster, timeout),
        fetch_runnable_pipelines(pg, timeout),
        fetch_lag_health(pg, timeout),
    );
    let elapsed = elapsed_millis(started.elapsed());
    match evaluate_dagster_health(
        &server_info,
        &orchestrator,
        dagster.location(),
        runnable_pipelines,
        lag_health.as_ref(),
        now,
    ) {
        DagsterVerdict::Healthy { version } => healthy(
            "dagster",
            "Dagster (Orchestration)",
            now,
            Some(elapsed),
            version,
        ),
        DagsterVerdict::Degraded { version, reason } => degraded(
            "dagster",
            "Dagster (Orchestration)",
            now,
            Some(elapsed),
            version,
            reason,
        ),
        DagsterVerdict::Unhealthy { reason } => unhealthy(
            "dagster",
            "Dagster (Orchestration)",
            now,
            Some(elapsed),
            reason,
        ),
    }
}

/// `server_info_url` is the full `.../server_info` URL (not a base) — callers
/// already hold `Config::dagster_url` (the GraphQL endpoint) and derive this
/// by replacing its `/graphql` suffix, same derivation `DgClient::is_alive`
/// already does internally.
async fn probe_dagster(
    http: &reqwest::Client,
    server_info_url: &str,
    dagster: &DgClient,
    pg: Option<&PgPool>,
) -> ServiceHealth {
    probe_dagster_with_timeout(http, server_info_url, dagster, pg, PROBE_TIMEOUT).await
}

/// Strips everything from the first `/` after the scheme's `://` onward
/// (keeping only `scheme://host:port`) — `lakekeeper_catalog_uri`'s
/// default already includes a `/catalog` path suffix that `/health`/
/// `/management/v1/info` do not hang off (verified live against a running
/// `lake-catalog` container — see the plan's "External signals verified"
/// table). A string with fewer than three `/`s is already a bare origin
/// and is returned unchanged.
#[must_use]
fn lakekeeper_probe_base(catalog_uri: &str) -> String {
    let Some(scheme_end) = catalog_uri.find("://") else {
        return catalog_uri.to_owned();
    };
    let after_scheme = scheme_end + 3;
    match catalog_uri[after_scheme..].find('/') {
        Some(offset) => catalog_uri[..after_scheme + offset].to_owned(),
        None => catalog_uri.to_owned(),
    }
}

async fn probe_lakekeeper(http: &reqwest::Client, base: &str) -> ServiceHealth {
    let now = OffsetDateTime::now_utc();
    let started = Instant::now();
    let health_attempt =
        tokio::time::timeout(PROBE_TIMEOUT, http.get(format!("{base}/health")).send()).await;
    let elapsed = elapsed_millis(started.elapsed());
    let ok = matches!(&health_attempt, Ok(Ok(resp)) if resp.status().is_success());
    if !ok {
        return unhealthy(
            "lakekeeper",
            "Iceberg + Lakekeeper (Open tables)",
            now,
            Some(elapsed),
            match health_attempt {
                Ok(Ok(resp)) => format!("unexpected response ({})", resp.status().as_u16()),
                Ok(Err(_)) => "unreachable".to_owned(),
                Err(_) => "timed out".to_owned(),
            },
        );
    }
    // `/management/v1/info` is best-effort: a failure here does not flip
    // `ok` to `false` — `/health` already answered that question — it
    // only leaves `version` unset.
    let version = tokio::time::timeout(
        PROBE_TIMEOUT,
        http.get(format!("{base}/management/v1/info")).send(),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .filter(|resp| resp.status().is_success());
    let version = match version {
        Some(resp) => resp
            .json::<serde_json::Value>()
            .await
            .ok()
            .and_then(|body| {
                body.get("version")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
            }),
        None => None,
    };
    healthy(
        "lakekeeper",
        "Iceberg + Lakekeeper (Open tables)",
        now,
        Some(elapsed),
        version,
    )
}

/// Never `checked: false` -> dial. When either
/// `rustfs_access_key_secret_ref`/`rustfs_secret_key_secret_ref` is
/// unconfigured, this returns [`unknown`] and never builds a resolver or
/// touches the network at all — an unconfigured credential is a config
/// gap, not a probed failure (WS5 plan review U5/Y1's exact posture,
/// applied to `RustFS` too).
///
/// The client, and the exact-match resolver that gates its credentials
/// (never `AppState::connector_secret_resolver`, which refuses both refs,
/// WS5 plan review U5), come from [`rustfs_client::build_client`], the one
/// builder this probe shares with `upload_store`.
///
/// Deliberately takes only `&Config` — no `DynSecretResolver`/
/// `connector_secret_resolver` parameter — so a future edit cannot widen
/// this function's signature to silently reintroduce the wrong resolver
/// (WS5 plan review U5's own regression-test ask).
async fn probe_rustfs(config: &Config) -> ServiceHealth {
    let now = OffsetDateTime::now_utc();
    let client = match rustfs_client::build_client(config).await {
        Ok(client) => client,
        Err(RustfsClientError::NotConfigured) => {
            return unknown("rustfs", "RustFS (Object storage)", now);
        }
        Err(RustfsClientError::CredentialUnavailable(_)) => {
            return unhealthy(
                "rustfs",
                "RustFS (Object storage)",
                now,
                None,
                "credential unavailable",
            );
        }
        Err(RustfsClientError::Misconfigured(_)) => {
            return unhealthy(
                "rustfs",
                "RustFS (Object storage)",
                now,
                None,
                "misconfigured",
            );
        }
    };
    let started = Instant::now();
    let attempt = tokio::time::timeout(PROBE_TIMEOUT, client.list_with_delimiter(None)).await;
    let elapsed = elapsed_millis(started.elapsed());
    match attempt {
        Ok(Ok(_)) => healthy(
            "rustfs",
            "RustFS (Object storage)",
            now,
            Some(elapsed),
            None,
        ),
        Ok(Err(err)) => unhealthy(
            "rustfs",
            "RustFS (Object storage)",
            now,
            Some(elapsed),
            classify_object_store_error(&err),
        ),
        Err(_) => unhealthy(
            "rustfs",
            "RustFS (Object storage)",
            now,
            Some(elapsed),
            "timed out",
        ),
    }
}

async fn probe_openfga(http: &reqwest::Client, base: &str) -> ServiceHealth {
    let now = OffsetDateTime::now_utc();
    let started = Instant::now();
    let attempt =
        tokio::time::timeout(PROBE_TIMEOUT, http.get(format!("{base}/healthz")).send()).await;
    let elapsed = elapsed_millis(started.elapsed());
    match attempt {
        Ok(Ok(resp)) if resp.status().is_success() => healthy(
            "openfga",
            "OpenFGA (Authorization)",
            now,
            Some(elapsed),
            None,
        ),
        Ok(Ok(resp)) => unhealthy(
            "openfga",
            "OpenFGA (Authorization)",
            now,
            Some(elapsed),
            format!("unexpected response ({})", resp.status().as_u16()),
        ),
        Ok(Err(_)) => unhealthy(
            "openfga",
            "OpenFGA (Authorization)",
            now,
            Some(elapsed),
            "unreachable",
        ),
        Err(_) => unhealthy(
            "openfga",
            "OpenFGA (Authorization)",
            now,
            Some(elapsed),
            "timed out",
        ),
    }
}

async fn probe_openfga_if_configured(http: &reqwest::Client, url: Option<&str>) -> ServiceHealth {
    match url {
        None => unknown(
            "openfga",
            "OpenFGA (Authorization)",
            OffsetDateTime::now_utc(),
        ),
        Some(base) => probe_openfga(http, base).await,
    }
}

/// `version` is always `None` — Trino's `/v1/info` response shape was
/// never observed live (the `trino` compose profile was not running when
/// this plan was written; see the plan's honesty-check note 3). A future
/// editor should fill `version` in only after checking a real response
/// body, not guess a field name.
async fn probe_trino(http: &reqwest::Client, base: &str) -> ServiceHealth {
    let now = OffsetDateTime::now_utc();
    let started = Instant::now();
    let attempt =
        tokio::time::timeout(PROBE_TIMEOUT, http.get(format!("{base}/v1/info")).send()).await;
    let elapsed = elapsed_millis(started.elapsed());
    match attempt {
        Ok(Ok(resp)) if resp.status().is_success() => healthy(
            "trino",
            "Trino (Federated query engine)",
            now,
            Some(elapsed),
            None,
        ),
        Ok(Ok(resp)) => unhealthy(
            "trino",
            "Trino (Federated query engine)",
            now,
            Some(elapsed),
            format!("unexpected response ({})", resp.status().as_u16()),
        ),
        Ok(Err(_)) => unhealthy(
            "trino",
            "Trino (Federated query engine)",
            now,
            Some(elapsed),
            "unreachable",
        ),
        Err(_) => unhealthy(
            "trino",
            "Trino (Federated query engine)",
            now,
            Some(elapsed),
            "timed out",
        ),
    }
}

async fn probe_trino_if_configured(http: &reqwest::Client, url: Option<&str>) -> ServiceHealth {
    match url {
        None => unknown(
            "trino",
            "Trino (Federated query engine)",
            OffsetDateTime::now_utc(),
        ),
        Some(base) => probe_trino(http, base).await,
    }
}

/// `Lakekeeper` is probed only when `LAKEKEEPER_CATALOG_URI` is set to a
/// non-empty value. Unlike `trino_health_url`/`openfga_url` (both
/// `Option<String>`), `lakekeeper_catalog_uri` is a plain `String` with a
/// compose-shaped default, so before this a deployment that simply does not
/// run a catalog had no way to say so: the probe always fired, always
/// failed, and the console reported a permanent `unhealthy` for a service
/// that was never meant to be there. "Not deployed" and "deployed and
/// broken" are different facts (AGENTS.md principle 2) — an empty value is
/// the opt-out, reported `unknown`/`checked: false` exactly like the other
/// two optional services.
async fn probe_lakekeeper_if_configured(
    http: &reqwest::Client,
    catalog_uri: &str,
) -> ServiceHealth {
    if catalog_uri.trim().is_empty() {
        return unknown(
            "lakekeeper",
            "Iceberg + Lakekeeper (Open tables)",
            OffsetDateTime::now_utc(),
        );
    }
    probe_lakekeeper(http, &lakekeeper_probe_base(catalog_uri)).await
}

/// Which engines this installation actually runs, as far as the health
/// probe is concerned. `BI-44`'s one-engine rule is applied here, once, so
/// the reported rows and the dials can never disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EngineProbePlan {
    /// Whether `ClickHouse` is deployed here.
    clickhouse: bool,
    /// Whether `Trino` is deployed here.
    trino: bool,
}

/// The engine plan for a config. Only `bi-only` narrows it: the full stack
/// keeps the two independently-configured probes exactly as before.
fn engine_probe_plan(config: &Config) -> EngineProbePlan {
    if !config.is_bi_only() {
        return EngineProbePlan {
            clickhouse: true,
            trino: true,
        };
    }
    match config.query_engine {
        crate::config::QueryEngine::ClickHouse => EngineProbePlan {
            clickhouse: true,
            trino: false,
        },
        crate::config::QueryEngine::Trino => EngineProbePlan {
            clickhouse: false,
            trino: true,
        },
    }
}

/// Probe all six services concurrently, in this fixed, documented order:
/// `clickhouse, dagster, lakekeeper, rustfs, openfga, trino`. "No fixed
/// list" in the grand plan means the ROUTE does not hardcode a subset for
/// the reader to filter — not that the probe set itself is dynamic; these
/// six are exactly `docker-compose.yml`'s core stack plus the two
/// genuinely optional services.
///
/// In `bi-only` mode the six ROWS stay (the console reads them by id), but
/// only the chosen engine's row is a real probe; the rest are honest
/// `checked: false` rows, including the engine that was not started.
pub async fn probe_all(state: &AppState) -> Vec<ServiceHealth> {
    if state.config.is_bi_only() {
        let plan = engine_probe_plan(&state.config);
        let now = OffsetDateTime::now_utc();
        let clickhouse = if plan.clickhouse {
            probe_clickhouse(&state.clickhouse).await
        } else {
            unknown("clickhouse", "ClickHouse (Hot analytical store)", now)
        };
        let trino = if plan.trino {
            // Config resolution already required an explicit TRINO_URL for
            // this mode, so `trino_url` is the operator's address, not the
            // baked-in default of a profile that may never be started.
            probe_trino(&reqwest::Client::new(), &state.config.trino_url).await
        } else {
            unknown("trino", "Trino (Federated query engine)", now)
        };
        let not_installed = |id, name| unknown(id, name, now);
        return vec![
            clickhouse,
            not_installed("dagster", "Dagster (Orchestration)"),
            not_installed("lakekeeper", "Iceberg + Lakekeeper (Open tables)"),
            not_installed("rustfs", "RustFS (Object storage)"),
            not_installed("openfga", "OpenFGA (Authorization)"),
            trino,
        ];
    }
    let http = reqwest::Client::new();
    let dagster_server_info_url = format!(
        "{}/server_info",
        state.config.dagster_url.replace("/graphql", "")
    );
    let (ch, dagster, lakekeeper, rustfs, openfga, trino) = tokio::join!(
        probe_clickhouse(&state.clickhouse),
        probe_dagster(
            &http,
            &dagster_server_info_url,
            &state.dagster,
            state.pg.as_deref(),
        ),
        probe_lakekeeper_if_configured(&http, &state.config.lakekeeper_catalog_uri),
        probe_rustfs(&state.config),
        probe_openfga_if_configured(&http, state.config.openfga_url.as_deref()),
        probe_trino_if_configured(&http, state.config.trino_health_url.as_deref()),
    );
    vec![ch, dagster, lakekeeper, rustfs, openfga, trino]
}

/// 15 s cache for [`probe_all`] (WS5) — see the module doc comment.
/// `None` until the first read.
pub type HealthCache = Arc<tokio::sync::Mutex<Option<(Vec<ServiceHealth>, OffsetDateTime)>>>;

/// How long a cached probe result may be served before a read re-probes.
const CACHE_WINDOW: time::Duration = time::Duration::seconds(15);

/// Core cache logic with an injected clock and probe fn, so the 15 s window
/// is tested without ever sleeping or touching a real clock.
async fn cached_probe_all_with<F, Fut>(
    cache: &HealthCache,
    now: impl Fn() -> OffsetDateTime,
    probe: F,
) -> Vec<ServiceHealth>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Vec<ServiceHealth>>,
{
    let mut guard = cache.lock().await;
    let current = now();
    if let Some((cached, checked_at)) = guard.as_ref()
        && current - *checked_at < CACHE_WINDOW
    {
        return cached.clone();
    }
    let fresh = probe().await;
    *guard = Some((fresh.clone(), current));
    fresh
}

/// Production entry point `routes::ops`/`routes::overview` call — never
/// serves a result whose own `checked_at` is more than [`CACHE_WINDOW`]
/// old; a read past the window always re-probes.
pub async fn cached_probe_all(state: &AppState) -> Vec<ServiceHealth> {
    cached_probe_all_with(&state.health_cache, OffsetDateTime::now_utc, || {
        probe_all(state)
    })
    .await
}

/// The single definition of "Trino compaction is available on this
/// deployment", used by OPS-21's table-detail warning and the
/// `/api/lakehouse/compaction-status` summary.
///
/// `trino_health_url` is set in compose even when the `trino` profile is off
/// (`TRINO_URL` has a host-agnostic default), so config alone cannot tell
/// "profile enabled" from "profile never started". The cached probe set is
/// the same one `/api/ops/services` and `/api/overview` report: `checked`
/// rules out "never configured", and `ok` rules out "configured but the
/// coordinator is not running". Both must hold before the console may say
/// Trino can compact — otherwise it would be telling a reader that the
/// profile is on while the Services table shows it unreachable.
#[must_use]
pub fn trino_compaction_available(probes: &[ServiceHealth]) -> bool {
    probes.iter().any(|h| h.id == "trino" && h.checked && h.ok)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn healthy_orchestrator_graphql_body(now_unix: f64) -> serde_json::Value {
        json!({
            "data": {
                "workspaceOrError": {
                    "__typename": "Workspace",
                    "locationEntries": [
                        {
                            "name": "dispar_orchestrate.definitions",
                            "loadStatus": "LOADED",
                            "updatedTimestamp": now_unix - 10.0,
                            "locationOrLoadError": { "__typename": "RepositoryLocation" }
                        }
                    ]
                },
                "instance": {
                    "daemonHealth": {
                        "allDaemonStatuses": [
                            {
                                "daemonType": "SCHEDULER",
                                "required": true,
                                "lastHeartbeatTime": now_unix - 5.0,
                                "lastHeartbeatErrors": []
                            },
                            {
                                "daemonType": "SENSOR",
                                "required": true,
                                "lastHeartbeatTime": now_unix - 5.0,
                                "lastHeartbeatErrors": []
                            },
                            {
                                "daemonType": "QUEUED_RUN_COORDINATOR",
                                "required": true,
                                "lastHeartbeatTime": now_unix - 5.0,
                                "lastHeartbeatErrors": []
                            }
                        ]
                    }
                },
                "repositoriesOrError": {
                    "__typename": "RepositoryConnection",
                    "nodes": [
                        {
                            "name": "__repository__",
                            "jobs": [
                                { "name": "ingest_job" }
                            ]
                        }
                    ]
                }
            }
        })
    }

    fn healthy_orchestrator_status(now_unix: f64) -> OrchestratorStatus {
        use lakehouse_dagster::{CodeLocationStatus, DaemonStatus};
        OrchestratorStatus {
            workspace_ok: true,
            locations: vec![CodeLocationStatus {
                name: "dispar_orchestrate.definitions".to_owned(),
                load_status: "LOADED".to_owned(),
                updated_timestamp: now_unix - 10.0,
                load_result: Some(LocationLoadResult::Loaded),
            }],
            daemons: vec![
                DaemonStatus {
                    daemon_type: "SCHEDULER".to_owned(),
                    required: true,
                    last_heartbeat_time: Some(now_unix - 10.0),
                    last_heartbeat_error_count: 0,
                },
                DaemonStatus {
                    daemon_type: "SENSOR".to_owned(),
                    required: true,
                    last_heartbeat_time: Some(now_unix - 10.0),
                    last_heartbeat_error_count: 0,
                },
                DaemonStatus {
                    daemon_type: "QUEUED_RUN_COORDINATOR".to_owned(),
                    required: true,
                    last_heartbeat_time: Some(now_unix - 10.0),
                    last_heartbeat_error_count: 0,
                },
            ],
            loaded_jobs: vec!["ingest_job".to_owned()],
        }
    }

    #[tokio::test]
    async fn dagster_probe_reports_version_from_server_info() {
        let server = MockServer::start().await;
        let now_unix = unix_secs_f64(OffsetDateTime::now_utc());
        Mock::given(method("GET"))
            .and(path("/server_info"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({ "dagster_version": "1.13.17" })),
            )
            .mount(&server)
            .await;
        // OPS-42: Dagster health now requires a healthy GraphQL orchestrator
        // status alongside `/server_info`; mount both so a green probe reflects
        // loaded code location + fresh required daemon heartbeats.
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(healthy_orchestrator_graphql_body(now_unix)),
            )
            .mount(&server)
            .await;
        let dg = DgClient::new(format!("{}/graphql", server.uri()));
        let health = probe_dagster(
            &reqwest::Client::new(),
            &format!("{}/server_info", server.uri()),
            &dg,
            None,
        )
        .await;
        assert!(health.ok);
        assert_eq!(health.health_label(), "healthy");
        assert_eq!(health.version.as_deref(), Some("1.13.17"));
        assert!(health.error.is_none());
        assert!(health.reason.is_none());
    }

    #[tokio::test]
    async fn dagster_probe_classifies_a_timeout_without_leaking_the_raw_error() {
        // An unroutable address -- the probe must time out inside its own
        // 3s bound, not hang the whole probe_all() call, and must never
        // format the wrapped reqwest::Error (would leak host/port).
        let dg = DgClient::new("http://127.0.0.1:1/graphql".to_owned());
        let health = probe_dagster(
            &reqwest::Client::new(),
            "http://127.0.0.1:1/server_info",
            &dg,
            None,
        )
        .await;
        assert!(!health.ok);
        let err = health.error.as_deref().unwrap();
        assert!(
            !err.contains("127.0.0.1"),
            "leaked the dialed address: {err}"
        );
    }

    /// OPS-42: a `PythonError` code-location load failure makes Dagster
    /// `unhealthy` with a fixed classified reason and NEVER leaks raw
    /// traceback/message text into `reason` or `error`.
    #[tokio::test]
    async fn dagster_probe_python_error_location_is_unhealthy_without_leaking_raw_text() {
        let server = MockServer::start().await;
        let now_unix = unix_secs_f64(OffsetDateTime::now_utc());
        Mock::given(method("GET"))
            .and(path("/server_info"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({ "dagster_version": "1.13.20" })),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "workspaceOrError": {
                        "__typename": "Workspace",
                        "locationEntries": [
                            {
                                "name": "dispar_orchestrate.definitions",
                                "loadStatus": "LOADED",
                                "updatedTimestamp": now_unix - 10.0,
                                "locationOrLoadError": {
                                    "__typename": "PythonError",
                                    "message": "Traceback: postgres://secret@db/app failed"
                                }
                            }
                        ]
                    },
                    "instance": {
                        "daemonHealth": {
                            "allDaemonStatuses": [
                                { "daemonType": "SCHEDULER", "required": true, "lastHeartbeatTime": now_unix - 5.0, "lastHeartbeatErrors": [] },
                                { "daemonType": "SENSOR", "required": true, "lastHeartbeatTime": now_unix - 5.0, "lastHeartbeatErrors": [] },
                                { "daemonType": "QUEUED_RUN_COORDINATOR", "required": true, "lastHeartbeatTime": now_unix - 5.0, "lastHeartbeatErrors": [] }
                            ]
                        }
                    },
                    "repositoriesOrError": {
                        "__typename": "RepositoryConnection",
                        "nodes": []
                    }
                }
            })))
            .mount(&server)
            .await;

        let dg = DgClient::new(format!("{}/graphql", server.uri()));
        let health = probe_dagster(
            &reqwest::Client::new(),
            &format!("{}/server_info", server.uri()),
            &dg,
            None,
        )
        .await;
        assert!(!health.ok);
        assert!(!health.degraded);
        assert_eq!(health.health_label(), "unhealthy");
        assert_eq!(
            health.reason.as_deref(),
            Some("code location failed to load")
        );
        let serialized = serde_json::to_string(&health).unwrap();
        assert!(!serialized.contains("Traceback"));
        assert!(!serialized.contains("postgres://secret"));
    }

    /// OPS-42: a GraphQL timeout after a healthy `/server_info` produces
    /// `unhealthy` with `"orchestrator probe timed out"`.
    #[tokio::test]
    async fn dagster_probe_graphql_timeout_is_unhealthy_with_classified_reason() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/server_info"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({ "dagster_version": "1.13.20" })),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_secs(2))
                    .set_body_json(json!({ "data": {} })),
            )
            .mount(&server)
            .await;

        let dg = DgClient::new(format!("{}/graphql", server.uri()));
        let health = probe_dagster_with_timeout(
            &reqwest::Client::new(),
            &format!("{}/server_info", server.uri()),
            &dg,
            None,
            Duration::from_millis(80),
        )
        .await;
        assert!(!health.ok);
        assert!(!health.degraded);
        assert_eq!(health.health_label(), "unhealthy");
        assert_eq!(
            health.reason.as_deref(),
            Some("orchestrator probe timed out")
        );
    }

    #[test]
    fn evaluate_dagster_health_flags_stale_sensor_heartbeat_as_unhealthy() {
        let now = OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let now_unix = unix_secs_f64(now);
        let mut status = healthy_orchestrator_status(now_unix);
        // SENSOR heartbeat 10 minutes (600s) old.
        status.daemons[1].last_heartbeat_time = Some(now_unix - 600.0);

        let verdict = evaluate_dagster_health(
            &ServerInfoProbe::Reachable {
                version: Some("1.13.20".to_owned()),
            },
            &OrchestratorQueryProbe::Ok(status),
            "dispar_orchestrate.definitions",
            None,
            None,
            now,
        );
        assert_eq!(
            verdict,
            DagsterVerdict::Unhealthy {
                reason: "orchestrator daemon heartbeat stale (SENSOR)".to_owned(),
            }
        );
    }

    #[test]
    fn evaluate_dagster_health_flags_missing_required_daemon_heartbeat_as_unhealthy() {
        let now = OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let now_unix = unix_secs_f64(now);
        let mut status = healthy_orchestrator_status(now_unix);
        status.daemons[2].last_heartbeat_time = None;

        let verdict = evaluate_dagster_health(
            &ServerInfoProbe::Reachable {
                version: Some("1.13.20".to_owned()),
            },
            &OrchestratorQueryProbe::Ok(status),
            "dispar_orchestrate.definitions",
            None,
            None,
            now,
        );
        assert_eq!(
            verdict,
            DagsterVerdict::Unhealthy {
                reason: "orchestrator daemon heartbeat missing (QUEUED_RUN_COORDINATOR)".to_owned(),
            }
        );
    }

    #[test]
    fn evaluate_dagster_health_flags_missing_code_location_as_unhealthy() {
        let now = OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let now_unix = unix_secs_f64(now);
        let mut status = healthy_orchestrator_status(now_unix);
        status.locations.clear();

        let verdict = evaluate_dagster_health(
            &ServerInfoProbe::Reachable {
                version: Some("1.13.20".to_owned()),
            },
            &OrchestratorQueryProbe::Ok(status),
            "dispar_orchestrate.definitions",
            None,
            None,
            now,
        );
        assert_eq!(
            verdict,
            DagsterVerdict::Unhealthy {
                reason: "code location missing".to_owned(),
            }
        );
    }

    #[test]
    fn evaluate_dagster_health_respects_loading_grace_window() {
        let now = OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let now_unix = unix_secs_f64(now);

        let mut loading_fresh = healthy_orchestrator_status(now_unix);
        loading_fresh.locations[0].load_status = "LOADING".to_owned();
        loading_fresh.locations[0].load_result = None;
        loading_fresh.locations[0].updated_timestamp = now_unix - 30.0;
        assert_eq!(
            evaluate_dagster_health(
                &ServerInfoProbe::Reachable {
                    version: Some("1.13.20".to_owned()),
                },
                &OrchestratorQueryProbe::Ok(loading_fresh),
                "dispar_orchestrate.definitions",
                None,
                None,
                now,
            ),
            DagsterVerdict::Healthy {
                version: Some("1.13.20".to_owned()),
            }
        );

        let mut loading_stuck = healthy_orchestrator_status(now_unix);
        loading_stuck.locations[0].load_status = "LOADING".to_owned();
        loading_stuck.locations[0].load_result = None;
        loading_stuck.locations[0].updated_timestamp = now_unix - 180.0;
        assert_eq!(
            evaluate_dagster_health(
                &ServerInfoProbe::Reachable {
                    version: Some("1.13.20".to_owned()),
                },
                &OrchestratorQueryProbe::Ok(loading_stuck),
                "dispar_orchestrate.definitions",
                None,
                None,
                now,
            ),
            DagsterVerdict::Degraded {
                version: Some("1.13.20".to_owned()),
                reason: "code location still loading".to_owned(),
            }
        );
    }

    #[test]
    fn evaluate_dagster_health_detects_authored_pipeline_drift_after_grace_window() {
        let now = OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let now_unix = unix_secs_f64(now);
        let status = healthy_orchestrator_status(now_unix);
        let old_write = now - time::Duration::seconds(180);

        let verdict = evaluate_dagster_health(
            &ServerInfoProbe::Reachable {
                version: Some("1.13.20".to_owned()),
            },
            &OrchestratorQueryProbe::Ok(status),
            "dispar_orchestrate.definitions",
            Some((5, Some(old_write))),
            None,
            now,
        );
        assert_eq!(
            verdict,
            DagsterVerdict::Degraded {
                version: Some("1.13.20".to_owned()),
                reason: "authored pipelines not loaded (0 of 5)".to_owned(),
            }
        );
    }

    #[test]
    fn evaluate_dagster_health_allows_authored_pipeline_mismatch_within_grace_window() {
        let now = OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let now_unix = unix_secs_f64(now);
        let status = healthy_orchestrator_status(now_unix);
        let recent_write = now - time::Duration::seconds(45);

        let verdict = evaluate_dagster_health(
            &ServerInfoProbe::Reachable {
                version: Some("1.13.20".to_owned()),
            },
            &OrchestratorQueryProbe::Ok(status),
            "dispar_orchestrate.definitions",
            Some((5, Some(recent_write))),
            None,
            now,
        );
        assert_eq!(
            verdict,
            DagsterVerdict::Healthy {
                version: Some("1.13.20".to_owned()),
            }
        );
    }

    #[test]
    fn evaluate_dagster_health_reports_degraded_when_lag_checks_are_behind() {
        use lakehouse_store::pipelines::{LagCheckCycle, LagHealthSummary};

        let now = OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let now_unix = unix_secs_f64(now);
        let status = healthy_orchestrator_status(now_unix);

        // 1. waiting_count > 0 -> Degraded immediately.
        let behind = LagHealthSummary {
            active_lag_count: 10,
            last_lag_write_at: Some(now - time::Duration::seconds(300)),
            latest_cycle: Some(LagCheckCycle {
                id: 1,
                started_at: now - time::Duration::seconds(25),
                finished_at: now - time::Duration::seconds(5),
                checked_count: 6,
                waiting_count: 4,
                budget_exhausted: true,
            }),
        };
        assert_eq!(
            evaluate_dagster_health(
                &ServerInfoProbe::Reachable {
                    version: Some("1.13.20".to_owned()),
                },
                &OrchestratorQueryProbe::Ok(status.clone()),
                "dispar_orchestrate.definitions",
                None,
                Some(&behind),
                now,
            ),
            DagsterVerdict::Degraded {
                version: Some("1.13.20".to_owned()),
                reason: "lag checks behind: 4 waiting".to_owned(),
            }
        );

        // 2. Fresh cycle with waiting_count == 0 -> Healthy.
        let fresh = LagHealthSummary {
            active_lag_count: 10,
            last_lag_write_at: Some(now - time::Duration::seconds(300)),
            latest_cycle: Some(LagCheckCycle {
                id: 2,
                started_at: now - time::Duration::seconds(20),
                finished_at: now - time::Duration::seconds(10),
                checked_count: 10,
                waiting_count: 0,
                budget_exhausted: false,
            }),
        };
        assert_eq!(
            evaluate_dagster_health(
                &ServerInfoProbe::Reachable {
                    version: Some("1.13.20".to_owned()),
                },
                &OrchestratorQueryProbe::Ok(status),
                "dispar_orchestrate.definitions",
                None,
                Some(&fresh),
                now,
            ),
            DagsterVerdict::Healthy {
                version: Some("1.13.20".to_owned()),
            }
        );
    }

    #[test]
    fn evaluate_dagster_health_reports_degraded_on_stale_lag_cycle_after_grace_window() {
        use lakehouse_store::pipelines::{LagCheckCycle, LagHealthSummary};

        let now = OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let now_unix = unix_secs_f64(now);
        let status = healthy_orchestrator_status(now_unix);

        // 3. Stale cycle (> 120 s) past write grace window -> Degraded.
        let stale = LagHealthSummary {
            active_lag_count: 3,
            last_lag_write_at: Some(now - time::Duration::seconds(300)),
            latest_cycle: Some(LagCheckCycle {
                id: 3,
                started_at: now - time::Duration::seconds(200),
                finished_at: now - time::Duration::seconds(180),
                checked_count: 3,
                waiting_count: 0,
                budget_exhausted: false,
            }),
        };
        assert_eq!(
            evaluate_dagster_health(
                &ServerInfoProbe::Reachable {
                    version: Some("1.13.20".to_owned()),
                },
                &OrchestratorQueryProbe::Ok(status.clone()),
                "dispar_orchestrate.definitions",
                None,
                Some(&stale),
                now,
            ),
            DagsterVerdict::Degraded {
                version: Some("1.13.20".to_owned()),
                reason: "lag checks behind: 3 waiting".to_owned(),
            }
        );

        // 4. Newly created lag pipeline within 120 s grace window -> Healthy.
        let within_grace = LagHealthSummary {
            active_lag_count: 1,
            last_lag_write_at: Some(now - time::Duration::seconds(30)),
            latest_cycle: None,
        };
        assert_eq!(
            evaluate_dagster_health(
                &ServerInfoProbe::Reachable {
                    version: Some("1.13.20".to_owned()),
                },
                &OrchestratorQueryProbe::Ok(status),
                "dispar_orchestrate.definitions",
                None,
                Some(&within_grace),
                now,
            ),
            DagsterVerdict::Healthy {
                version: Some("1.13.20".to_owned()),
            }
        );
    }

    /// BLD-24 D4a: a real `pipeline_lag_check_cycle` row with `waiting_count > 0`
    /// while an active lag pipeline exists surfaces `degraded` with
    /// `"lag checks behind: N waiting"` from `probe_dagster`.
    #[sqlx::test(migrations = "../../migrations")]
    async fn dagster_probe_surfaces_degraded_when_lag_cycle_has_waiting(pool: PgPool) {
        use lakehouse_store::pipelines::{self, CreatePipelineInput, TargetLag};

        pipelines::create_pipeline(
            &pool,
            &CreatePipelineInput {
                published: Vec::new(),
                on_column_change: "replace".to_owned(),
                incremental_strategy: "append".to_owned(),
                partition_granularity: "day".to_owned(),
                lookback_hours: 0,
                inputs: Vec::new(),
                steps: Vec::new(),
                name: "lag_health_test".to_owned(),
                kind: "batch".to_owned(),
                source_zone: "bronze".to_owned(),
                source_table: "orders".to_owned(),
                incremental_column: None,
                transforms: Vec::new(),
                fbic_enabled: false,
                target_zone: "silver".to_owned(),
                target_table: "orders_clean".to_owned(),
                schedule: "manual".to_owned(),
                owner: None,
                description: None,
                max_retries: None,
                tenant_id: None,
                depends_on: Vec::new(),
                connector_id: None,
                id: Some("pl-lag-health".to_owned()),
                target_lag: Some(TargetLag::Lag { minutes: 5 }),
                run_as: None,
            },
            None,
        )
        .await
        .expect("create active lag pipeline");
        pipelines::set_status(&pool, "pl-lag-health", "ready")
            .await
            .expect("activate lag pipeline");

        let now = OffsetDateTime::now_utc();
        pipelines::record_lag_check_cycle(
            &pool,
            now - time::Duration::seconds(20),
            now,
            2,
            7,
            true,
        )
        .await
        .expect("record lag cycle with waiting > 0");

        let server = MockServer::start().await;
        let now_unix = unix_secs_f64(now);
        Mock::given(method("GET"))
            .and(path("/server_info"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({ "dagster_version": "1.13.20" })),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(healthy_orchestrator_graphql_body(now_unix)),
            )
            .mount(&server)
            .await;

        let dg = DgClient::new(format!("{}/graphql", server.uri()));
        let health = probe_dagster(
            &reqwest::Client::new(),
            &format!("{}/server_info", server.uri()),
            &dg,
            Some(&pool),
        )
        .await;

        assert!(!health.ok);
        assert!(health.degraded);
        assert_eq!(health.health_label(), "degraded");
        assert_eq!(
            health.reason.as_deref(),
            Some("lag checks behind: 7 waiting")
        );
    }

    #[test]
    fn clickhouse_probe_never_echoes_the_raw_server_error_body() {
        // ChError::Server(String) carries ClickHouse's raw response body
        // verbatim -- a probe failure must not pass that through into
        // ServiceHealth.error.
        let ch_error = ChError::Server(
            "Code: 62. DB::Exception: Syntax error: internal secret detail\n".to_owned(),
        );
        let classified = classify_ch_error(&ch_error);
        assert!(!classified.contains("internal secret detail"));
    }

    #[tokio::test]
    async fn lakekeeper_probe_derives_its_base_from_the_catalog_uri() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "health": "ok" })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/management/v1/info"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "version": "0.13.1" })))
            .mount(&server)
            .await;
        // `lakekeeper_catalog_uri` includes the `/catalog` REST path suffix
        // -- the health/info endpoints hang off the bare origin, not that
        // suffix, so the base must be derived by stripping any path
        // component, not by string concatenation onto the configured URI
        // as-is.
        let catalog_uri = format!("{}/catalog", server.uri());
        let health = probe_lakekeeper(
            &reqwest::Client::new(),
            &lakekeeper_probe_base(&catalog_uri),
        )
        .await;
        assert!(health.ok);
        assert_eq!(health.version.as_deref(), Some("0.13.1"));
    }

    #[test]
    fn lakekeeper_probe_base_strips_the_path_but_leaves_a_bare_origin_alone() {
        assert_eq!(
            lakekeeper_probe_base("http://localhost:8181/catalog"),
            "http://localhost:8181"
        );
        assert_eq!(
            lakekeeper_probe_base("http://localhost:8181"),
            "http://localhost:8181"
        );
    }

    #[tokio::test]
    async fn unconfigured_trino_and_openfga_report_unknown_without_a_probe() {
        let cfg = crate::config::Config::from_map(&std::collections::HashMap::new()).unwrap();
        let health =
            probe_trino_if_configured(&reqwest::Client::new(), cfg.trino_health_url.as_deref())
                .await;
        assert!(!health.ok);
        assert!(!health.checked);
        assert_eq!(health.health_label(), "unknown");

        let health =
            probe_openfga_if_configured(&reqwest::Client::new(), cfg.openfga_url.as_deref()).await;
        assert!(!health.checked);
        assert_eq!(health.health_label(), "unknown");
    }

    /// An empty `LAKEKEEPER_CATALOG_URI` means "this deployment does not run
    /// a catalog" and must report `unknown` without probing — not the
    /// permanent `unhealthy` a always-on probe produced for every
    /// catalog-less deployment.
    #[tokio::test]
    async fn unconfigured_lakekeeper_reports_unknown_without_a_probe() {
        let health = probe_lakekeeper_if_configured(&reqwest::Client::new(), "   ").await;
        assert!(!health.checked);
        assert!(!health.ok);
        assert_eq!(health.health_label(), "unknown");
    }

    #[tokio::test]
    async fn configured_trino_is_probed_and_checked() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/info"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let health =
            probe_trino_if_configured(&reqwest::Client::new(), Some(server.uri().as_str())).await;
        assert!(health.checked);
        assert!(health.ok);
        assert_eq!(
            health.version, None,
            "Trino's /v1/info shape was never observed live"
        );
    }

    // OPS-21: "Trino can compact" is `checked && ok`, never `ok` alone and
    // never an env-var guess. The three rows below are exactly the three
    // states the probe set produces.
    #[test]
    fn trino_compaction_available_only_when_the_probe_ran_and_succeeded() {
        fn trino(checked: bool, ok: bool) -> ServiceHealth {
            ServiceHealth {
                id: "trino",
                name: "trino",
                ok,
                degraded: false,
                checked,
                latency_ms: None,
                version: None,
                checked_at: "2026-11-23T00:00:00Z".to_owned(),
                error: None,
                reason: None,
            }
        }

        assert!(trino_compaction_available(&[trino(true, true)]));
        assert!(
            !trino_compaction_available(&[trino(true, false)]),
            "configured but unreachable (the `trino` profile is off) is not available"
        );
        assert!(
            !trino_compaction_available(&[trino(false, false)]),
            "never configured is not available either"
        );
        assert!(
            !trino_compaction_available(&[]),
            "no probe row means nothing measured, not available"
        );
    }

    /// WS5 plan review U5 -- an unconfigured `RustFS` credential must never
    /// be dialed or reported as an outage.
    #[tokio::test]
    async fn unconfigured_rustfs_reports_unknown_without_a_probe() {
        let cfg = crate::config::Config::from_map(&std::collections::HashMap::new()).unwrap();
        let health = probe_rustfs(&cfg).await;
        assert!(!health.checked);
        assert_eq!(health.health_label(), "unknown");
    }

    /// The exact-match resolver admits only the refs it was constructed
    /// with -- a probe-supplied ref that is NOT one of the two configured
    /// refs is refused, never silently resolved. Proves `probe_rustfs`
    /// cannot be widened to a general-purpose resolver without this test
    /// catching it.
    #[tokio::test]
    async fn exact_match_secret_resolver_refuses_anything_outside_its_allowlist() {
        let mut map = std::collections::HashMap::new();
        map.insert("RUSTFS_ACCESS_KEY".to_owned(), "irrelevant".to_owned());
        map.insert("DATABASE_URL".to_owned(), "postgres://leak".to_owned());
        let resolver = ExactMatchSecretResolver::new(
            lakehouse_core::secret::EnvSecretResolver::with_map(map),
            ["env:RUSTFS_ACCESS_KEY".to_owned()],
            "rustfs-health-probe",
        );
        assert!(resolver.resolve("env:RUSTFS_ACCESS_KEY").await.is_ok());
        let err = resolver.resolve("env:DATABASE_URL").await.unwrap_err();
        assert!(matches!(err, SecretError::NotAllowed { .. }));
    }

    #[test]
    fn health_label_maps_checked_and_ok_correctly() {
        let now = OffsetDateTime::now_utc();
        assert_eq!(unknown("x", "X", now).health_label(), "unknown");
        assert_eq!(
            degraded("x", "X", now, None, None, "slow").health_label(),
            "degraded"
        );
        assert_eq!(
            unhealthy("x", "X", now, None, "down").health_label(),
            "unhealthy"
        );
        assert_eq!(healthy("x", "X", now, None, None).health_label(), "healthy");
    }

    struct FixedClock(std::sync::atomic::AtomicI64);
    impl FixedClock {
        fn new(unix_seconds: i64) -> Self {
            Self(std::sync::atomic::AtomicI64::new(unix_seconds))
        }
        fn advance(&self, secs: i64) {
            self.0.fetch_add(secs, std::sync::atomic::Ordering::SeqCst);
        }
        fn now(&self) -> OffsetDateTime {
            OffsetDateTime::from_unix_timestamp(self.0.load(std::sync::atomic::Ordering::SeqCst))
                .unwrap_or(OffsetDateTime::UNIX_EPOCH)
        }
    }

    #[tokio::test]
    async fn cached_probe_is_not_reprobed_within_the_window() {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let cache: HealthCache = Arc::new(tokio::sync::Mutex::new(None));
        let clock = FixedClock::new(1_800_000_000);
        let probe = || {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { vec![] }
        };
        let _ = cached_probe_all_with(&cache, || clock.now(), probe).await;
        let _ = cached_probe_all_with(&cache, || clock.now(), probe).await;
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "second call within the 15s window must not re-probe"
        );
    }

    #[tokio::test]
    async fn cached_probe_is_reprobed_once_the_window_elapses() {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let cache: HealthCache = Arc::new(tokio::sync::Mutex::new(None));
        let clock = FixedClock::new(1_800_000_000);
        let probe = || {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { vec![] }
        };
        let _ = cached_probe_all_with(&cache, || clock.now(), probe).await;
        clock.advance(16);
        let _ = cached_probe_all_with(&cache, || clock.now(), probe).await;
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "a read past the 15s window must re-probe"
        );
    }

    /// `BI-44`: only one engine is dialed in a `bi-only` installation,
    /// while the full stack keeps both probes (and its unchanged posture
    /// of config-gated optional services).
    #[test]
    fn a_bi_only_installation_probes_only_the_chosen_engine() {
        let config = crate::config::Config::from_map(&std::collections::HashMap::new()).unwrap();
        assert_eq!(
            engine_probe_plan(&config),
            EngineProbePlan {
                clickhouse: true,
                trino: true
            }
        );
        let config = crate::config::Config::from_map(&std::collections::HashMap::from([
            ("LAKEHOUSE_INSTALL_MODE".to_owned(), "bi-only".to_owned()),
            ("LAKEHOUSE_QUERY_ENGINE".to_owned(), "trino".to_owned()),
            ("TRINO_URL".to_owned(), "http://trino:8080".to_owned()),
        ]))
        .unwrap();
        assert_eq!(
            engine_probe_plan(&config),
            EngineProbePlan {
                clickhouse: false,
                trino: true
            }
        );
        let config = crate::config::Config::from_map(&std::collections::HashMap::from([(
            "LAKEHOUSE_INSTALL_MODE".to_owned(),
            "bi-only".to_owned(),
        )]))
        .unwrap();
        assert_eq!(
            engine_probe_plan(&config),
            EngineProbePlan {
                clickhouse: true,
                trino: false
            }
        );
    }
}
