//! Periodic background drift reconciler for `Dagster` authored-pipeline jobs
//! (`BLD-23`, `LH-EXTRA-16`).
//!
//! When the `Dagster` code location fails to load, reloads stale/empty
//! definitions after transient API downtime, or misses an earlier reload
//! trigger, nothing previously retried the reload. This task runs every
//! [`RECONCILE_INTERVAL`] (60 s), compares the set of runnable authored
//! pipelines in `Postgres` against the `authored__*` jobs loaded in `Dagster`
//! (via [`DgClient::orchestrator_status`]), and requests a single-flight
//! reload through [`OrchestratorReloader`] whenever drift or a failed/unloaded
//! code location is detected.

use std::collections::BTreeSet;
use std::time::Duration;

use lakehouse_dagster::{DgClient, LocationLoadResult, OrchestratorStatus};
use lakehouse_store::PgPool;
use lakehouse_store::pipelines;

use crate::orchestrator_reloader::OrchestratorReloader;
use crate::routes::authored_pipelines;
use crate::state::AppState;

/// How often the background reconciler checks `Postgres` vs `Dagster` for
/// authored-pipeline drift (`BLD-23`).
pub const RECONCILE_INTERVAL: Duration = Duration::from_secs(60);

/// Minimum cooldown after a completed reload before the background reconciler
/// requests another reload on drift, preventing thundering-herd reloads right
/// after a write or reload finishes.
pub const RECONCILE_COOLDOWN: Duration = Duration::from_secs(10);

/// Why the reconciler decided `Dagster`'s loaded code location has drifted
/// from `Postgres`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriftReason {
    /// `workspaceOrError` did not resolve to `Workspace`.
    WorkspaceError,
    /// The expected code location was absent from `workspaceOrError`.
    LocationMissing,
    /// The expected code location reported a load error (`PythonError` or
    /// other non-`RepositoryLocation` union member).
    LocationLoadError,
    /// The expected code location has not finished loading (`load_result` is
    /// `None`) while runnable pipelines exist.
    LocationNotLoaded,
    /// The set of loaded `authored__*` jobs differs from the expected runnable
    /// pipelines in `Postgres`.
    JobSetMismatch {
        /// Expected `authored__*` jobs missing from `Dagster`.
        missing: Vec<String>,
        /// Extra `authored__*` jobs loaded in `Dagster` that are no longer
        /// runnable in `Postgres`.
        stale: Vec<String>,
    },
}

/// Result of a single [`reconcile_once`] pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileOutcome {
    /// Expected runnable `authored__*` jobs match what `Dagster` has loaded.
    InSync {
        /// Number of runnable authored pipelines verified in sync.
        expected_count: usize,
    },
    /// Drift was detected and a single-flight reload was scheduled.
    ReloadRequested {
        /// Classified reason that triggered the reload.
        reason: DriftReason,
    },
    /// Drift was detected, but a reload is already active or completed within
    /// the cooldown window so no duplicate reload was queued.
    ReloadSkippedRecent {
        /// Classified drift reason observed during the tick.
        reason: DriftReason,
    },
    /// `Dagster` could not be probed; logged and retried on the next tick.
    ProbeFailed,
    /// `Postgres` could not be queried; logged and retried on the next tick.
    StoreFailed,
}

/// Pure drift check comparing expected runnable `authored__*` job names
/// against an [`OrchestratorStatus`] snapshot for `expected_location`.
#[must_use]
pub fn detect_drift(
    expected_jobs: &BTreeSet<String>,
    status: &OrchestratorStatus,
    expected_location: &str,
) -> Option<DriftReason> {
    if !status.workspace_ok {
        return (!expected_jobs.is_empty()).then_some(DriftReason::WorkspaceError);
    }

    let Some(location) = status
        .locations
        .iter()
        .find(|loc| loc.name == expected_location)
    else {
        return (!expected_jobs.is_empty()).then_some(DriftReason::LocationMissing);
    };

    match location.load_result {
        Some(LocationLoadResult::Error) => {
            return (!expected_jobs.is_empty()).then_some(DriftReason::LocationLoadError);
        }
        None => {
            return (!expected_jobs.is_empty()).then_some(DriftReason::LocationNotLoaded);
        }
        Some(LocationLoadResult::Loaded) => {}
    }

    let loaded_authored: BTreeSet<String> = status
        .loaded_jobs
        .iter()
        .filter(|name| name.starts_with("authored__"))
        .cloned()
        .collect();

    let missing: Vec<String> = expected_jobs
        .difference(&loaded_authored)
        .cloned()
        .collect();
    let stale: Vec<String> = loaded_authored.difference(expected_jobs).cloned().collect();

    if !missing.is_empty() || !stale.is_empty() {
        return Some(DriftReason::JobSetMismatch { missing, stale });
    }

    None
}

/// Return the `Dagster` job name expected for an authored pipeline id.
#[must_use]
pub fn authored_job_name(pipeline_id: &str) -> String {
    authored_pipelines::job_name(pipeline_id)
}

/// Execute one reconciliation pass: read runnable authored pipelines from
/// `Postgres` (single query via [`pipelines::list_runnable_pipelines`]), probe
/// `Dagster` via [`DgClient::orchestrator_status`], and request a single-flight
/// reload via `reloader` when drift is found.
///
/// Kept as the four-argument entry point for callers with no installation
/// switches; [`reconcile_once_with_disabled_modules`] is the production path
/// that carries `ADM-5`'s switched-off modules.
pub async fn reconcile_once(
    pool: &PgPool,
    dagster: &DgClient,
    reloader: &OrchestratorReloader,
    cooldown: Duration,
) -> ReconcileOutcome {
    reconcile_once_with_disabled_modules(pool, dagster, reloader, cooldown, &[]).await
}

/// [`reconcile_once`] with the installation's switched-off modules (`ADM-5`).
///
/// `ADM-5 Opus review fix (B1)`: with `Module::Pipelines` disabled the
/// expected authored job set is empty and `Postgres` is not queried. Stale
/// `authored__*` jobs still loaded in `Dagster` are therefore seen once as
/// `JobSetMismatch`, which triggers one clean reload (the code location's own
/// `_fetch_authored_pipelines` returns zero jobs on `404 module_disabled`);
/// the next tick then finds nothing left to differ and stays `InSync`.
pub async fn reconcile_once_with_disabled_modules(
    pool: &PgPool,
    dagster: &DgClient,
    reloader: &OrchestratorReloader,
    cooldown: Duration,
    disabled_modules: &[crate::modules::Module],
) -> ReconcileOutcome {
    let expected_jobs = if crate::modules::is_disabled(
        disabled_modules,
        crate::modules::Module::Pipelines,
    ) {
        BTreeSet::new()
    } else {
        let page = match pipelines::list_runnable_pipelines(pool).await {
            Ok(page) => page,
            Err(err) => {
                tracing::warn!(
                    %err,
                    "orchestrator drift reconciler: failed to list runnable pipelines from Postgres"
                );
                return ReconcileOutcome::StoreFailed;
            }
        };
        page.pipelines
            .iter()
            .map(|p| authored_job_name(&p.id))
            .collect()
    };

    let status = match dagster.orchestrator_status().await {
        Ok(status) => status,
        Err(err) => {
            tracing::warn!(
                %err,
                "orchestrator drift reconciler: Dagster status probe failed; will retry on next tick"
            );
            return ReconcileOutcome::ProbeFailed;
        }
    };

    let Some(reason) = detect_drift(&expected_jobs, &status, dagster.location()) else {
        return ReconcileOutcome::InSync {
            expected_count: expected_jobs.len(),
        };
    };

    if reloader.request_reload_if_idle(cooldown) {
        tracing::warn!(
            ?reason,
            expected_count = expected_jobs.len(),
            location = dagster.location(),
            "orchestrator drift reconciler: drift detected; requesting code-location reload"
        );
        ReconcileOutcome::ReloadRequested { reason }
    } else {
        tracing::debug!(
            ?reason,
            expected_count = expected_jobs.len(),
            location = dagster.location(),
            "orchestrator drift reconciler: drift detected but reload is already active or recent"
        );
        ReconcileOutcome::ReloadSkippedRecent { reason }
    }
}

/// Spawn the 60 s background drift reconciler task if both `Postgres` and
/// `Dagster` are configured.
pub fn spawn(state: &AppState) {
    spawn_with_interval(state, RECONCILE_INTERVAL);
}

/// Spawn the background drift reconciler with an explicit tick interval.
///
/// Logs once and spawns nothing when `Postgres` is unconfigured or
/// `DAGSTER_URL` is empty.
pub fn spawn_with_interval(state: &AppState, interval: Duration) {
    let Some(pool) = state.pg.clone() else {
        tracing::warn!("no Postgres pool configured; orchestrator drift reconciler will not run");
        return;
    };
    if state.config.dagster_url.trim().is_empty() {
        tracing::warn!("DAGSTER_URL is empty; orchestrator drift reconciler will not run");
        return;
    }

    let dagster = std::sync::Arc::clone(&state.dagster);
    let reloader = state.orchestrator_reloader.clone();
    let disabled_modules = state.config.disabled_modules.clone();

    tokio::spawn(async move {
        let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            ticker.tick().await;
            let _ = reconcile_once_with_disabled_modules(
                &pool,
                &dagster,
                &reloader,
                RECONCILE_COOLDOWN,
                &disabled_modules,
            )
            .await;
        }
    });
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use lakehouse_dagster::CodeLocationStatus;

    use super::*;

    const TEST_LOCATION: &str = "dispar_orchestrate.definitions";

    fn loaded_status(jobs: &[&str]) -> OrchestratorStatus {
        OrchestratorStatus {
            workspace_ok: true,
            locations: vec![CodeLocationStatus {
                name: TEST_LOCATION.to_owned(),
                load_status: "LOADED".to_owned(),
                updated_timestamp: 1_700_000_000.0,
                load_result: Some(LocationLoadResult::Loaded),
            }],
            daemons: Vec::new(),
            loaded_jobs: jobs.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    fn set_of(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn detect_drift_returns_none_when_authored_jobs_match_ignoring_non_authored_jobs() {
        let expected = set_of(&["authored__pl_a", "authored__pl_b"]);
        let status = loaded_status(&[
            "ingest_job",
            "refresh_lakehouse",
            "authored__pl_a",
            "authored__pl_b",
        ]);
        assert_eq!(detect_drift(&expected, &status, TEST_LOCATION), None);
    }

    #[test]
    fn detect_drift_reports_missing_and_stale_authored_jobs() {
        let expected = set_of(&["authored__pl_a", "authored__pl_b"]);
        let status = loaded_status(&["authored__pl_a", "authored__pl_stale"]);
        assert_eq!(
            detect_drift(&expected, &status, TEST_LOCATION),
            Some(DriftReason::JobSetMismatch {
                missing: vec!["authored__pl_b".to_owned()],
                stale: vec!["authored__pl_stale".to_owned()],
            })
        );
    }

    #[test]
    fn detect_drift_reports_code_location_error_when_runnable_pipelines_exist() {
        let expected = set_of(&["authored__pl_a"]);
        let status = OrchestratorStatus {
            workspace_ok: true,
            locations: vec![CodeLocationStatus {
                name: TEST_LOCATION.to_owned(),
                load_status: "LOADED".to_owned(),
                updated_timestamp: 1_700_000_000.0,
                load_result: Some(LocationLoadResult::Error),
            }],
            daemons: Vec::new(),
            loaded_jobs: Vec::new(),
        };
        assert_eq!(
            detect_drift(&expected, &status, TEST_LOCATION),
            Some(DriftReason::LocationLoadError)
        );
    }

    #[test]
    fn detect_drift_reports_unloaded_location_and_workspace_error_when_runnable_exist() {
        let expected = set_of(&["authored__pl_a"]);
        let unloaded = OrchestratorStatus {
            workspace_ok: true,
            locations: vec![CodeLocationStatus {
                name: TEST_LOCATION.to_owned(),
                load_status: "LOADING".to_owned(),
                updated_timestamp: 1_700_000_000.0,
                load_result: None,
            }],
            daemons: Vec::new(),
            loaded_jobs: Vec::new(),
        };
        assert_eq!(
            detect_drift(&expected, &unloaded, TEST_LOCATION),
            Some(DriftReason::LocationNotLoaded)
        );

        let workspace_err = OrchestratorStatus {
            workspace_ok: false,
            locations: Vec::new(),
            daemons: Vec::new(),
            loaded_jobs: Vec::new(),
        };
        assert_eq!(
            detect_drift(&expected, &workspace_err, TEST_LOCATION),
            Some(DriftReason::WorkspaceError)
        );
    }

    #[test]
    fn detect_drift_ignores_location_errors_when_no_runnable_pipelines_exist() {
        let expected = BTreeSet::new();
        let status = OrchestratorStatus {
            workspace_ok: true,
            locations: vec![CodeLocationStatus {
                name: TEST_LOCATION.to_owned(),
                load_status: "LOADED".to_owned(),
                updated_timestamp: 1_700_000_000.0,
                load_result: Some(LocationLoadResult::Error),
            }],
            daemons: Vec::new(),
            loaded_jobs: Vec::new(),
        };
        assert_eq!(detect_drift(&expected, &status, TEST_LOCATION), None);
    }

    fn reconciler_status_body(jobs: &[&str]) -> serde_json::Value {
        let jobs: Vec<serde_json::Value> = jobs
            .iter()
            .map(|name| serde_json::json!({ "name": name }))
            .collect();
        serde_json::json!({
            "data": {
                "workspaceOrError": {
                    "__typename": "Workspace",
                    "locationEntries": [{
                        "name": TEST_LOCATION,
                        "loadStatus": "LOADED",
                        "updatedTimestamp": 1_700_000_000.0,
                        "locationOrLoadError": { "__typename": "RepositoryLocation" }
                    }]
                },
                "instance": { "daemonHealth": { "allDaemonStatuses": [] } },
                "repositoriesOrError": {
                    "__typename": "RepositoryConnection",
                    "nodes": [{
                        "name": "__repository__",
                        "jobs": jobs
                    }]
                }
            }
        })
    }

    /// `ADM-5 Opus review fix (B1)`: with `pipelines` switched off the
    /// reconciler never queries Postgres, treats the expected authored job set
    /// as empty, clears the stale loaded jobs with one reload and then stays
    /// in sync without reloading again.
    #[tokio::test]
    async fn pipelines_off_skips_the_store_query_and_converges_after_one_reload() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use wiremock::matchers::{body_string_contains, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_string_contains("workspaceOrError"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(reconciler_status_body(&["authored__pl_stale"])),
            )
            .mount(&server)
            .await;

        let dagster = DgClient::new(format!("{}/graphql", server.uri()));
        let reloads = Arc::new(AtomicUsize::new(0));
        let reloader = OrchestratorReloader::with_runner(Duration::from_millis(1), {
            let reloads = Arc::clone(&reloads);
            move || {
                let reloads = Arc::clone(&reloads);
                Box::pin(async move {
                    reloads.fetch_add(1, Ordering::SeqCst);
                    true
                })
            }
        });
        // `connect_lazy` performs no I/O. If the reconciler tried to list
        // runnable pipelines despite `pipelines` being off, this unreachable
        // pool would fail with `StoreFailed` instead of the reload outcome.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://nobody:nothing@127.0.0.1:1/none")
            .unwrap();
        let disabled = [crate::modules::Module::Pipelines];

        let first = reconcile_once_with_disabled_modules(
            &pool,
            &dagster,
            &reloader,
            Duration::ZERO,
            &disabled,
        )
        .await;
        assert_eq!(
            first,
            ReconcileOutcome::ReloadRequested {
                reason: DriftReason::JobSetMismatch {
                    missing: Vec::new(),
                    stale: vec!["authored__pl_stale".to_owned()],
                },
            }
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(reloads.load(Ordering::SeqCst), 1);

        // The reload's `_fetch_authored_pipelines` answered the empty set the
        // switched-off module returns, so the next tick has zero mismatch.
        server.reset().await;
        Mock::given(method("POST"))
            .and(body_string_contains("workspaceOrError"))
            .respond_with(ResponseTemplate::new(200).set_body_json(reconciler_status_body(&[])))
            .mount(&server)
            .await;
        let second = reconcile_once_with_disabled_modules(
            &pool,
            &dagster,
            &reloader,
            Duration::ZERO,
            &disabled,
        )
        .await;
        assert_eq!(second, ReconcileOutcome::InSync { expected_count: 0 });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(reloads.load(Ordering::SeqCst), 1);
    }
}
