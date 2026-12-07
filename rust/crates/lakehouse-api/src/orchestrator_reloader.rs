//! Single-flight, debounced `Dagster` code-location reloader (`BLD-23`,
//! `LH-EXTRA-16`).
//!
//! Previously every authored-pipeline write (`mark-ready`, edit, pause,
//! resume, delete, target-lag updates, assistant tools, and the `Run now`
//! fallback) called `DgClient::reload_location()` directly and concurrently.
//! Under burst writes that piled overlapping `reloadRepositoryLocation`
//! mutations onto `Dagster`'s gRPC code server.
//!
//! [`OrchestratorReloader`] funnels every reload through one in-process
//! coordinator:
//! - At most **one** reload executes at any time (single-flight).
//! - Burst writes arriving within [`DEFAULT_DEBOUNCE`] coalesce into one
//!   reload.
//! - Writes arriving while a reload is already in flight bump the requested
//!   generation and schedule at most **one** trailing reload once the
//!   in-flight reload completes — so 50 concurrent writes trigger at most 2
//!   reloads total without losing any mid-reload write.
//! - Callers that only need eventual convergence use
//!   [`OrchestratorReloader::request_reload`] (fire-and-forget); callers that
//!   must wait for a reload covering their write (e.g. `Run now`, `pause`,
//!   `resume`) use [`OrchestratorReloader::reload_and_wait`] with a bounded
//!   deadline.
//! - The 60 s drift reconciler uses
//!   [`OrchestratorReloader::request_reload_if_idle`] so an overlapping or
//!   just-completed reload is never piled onto.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lakehouse_dagster::DgClient;
use thiserror::Error;
use tokio::sync::watch;
use tokio::time::Instant;

/// Default debounce window before starting a reload (`BLD-23`). Short enough
/// to be imperceptible to interactive `pause`/`resume`/`Run now` callers while
/// coalescing rapid burst writes into a single code-location reload.
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(250);

/// Boxed future returned by an injectable reload runner.
pub type ReloadFuture = Pin<Box<dyn Future<Output = bool> + Send>>;

/// Why [`OrchestratorReloader::reload_and_wait`] did not observe a successful
/// reload before returning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ReloadWaitError {
    /// The caller's wall-clock deadline elapsed before a reload covering this
    /// request completed.
    #[error("orchestrator reload timed out")]
    TimedOut,
    /// The reload covering this request completed with an upstream failure or
    /// refusal.
    #[error("orchestrator reload failed")]
    Failed,
    /// No `Tokio` runtime was available to drive the background reload task.
    #[error("orchestrator reloader unavailable")]
    Unavailable,
}

#[derive(Debug, Default)]
struct ReloaderState {
    requested_gen: u64,
    worker_active: bool,
    last_completed_at: Option<Instant>,
}

#[derive(Debug, Clone, Copy, Default)]
struct CompletedReload {
    covered_gen: u64,
    succeeded: bool,
}

struct Inner {
    debounce: Duration,
    runner: Arc<dyn Fn() -> ReloadFuture + Send + Sync>,
    state: Mutex<ReloaderState>,
    completed_tx: watch::Sender<CompletedReload>,
}

/// Ensures `worker_active` is cleared even if the spawned reload task is
/// cancelled or aborted unexpectedly, so the reloader can never wedge.
struct WorkerGuard {
    inner: Arc<Inner>,
    active: bool,
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        if self.active {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.worker_active = false;
        }
    }
}

/// Single-flight, debounced coordinator for `Dagster` code-location reloads.
///
/// Cheap to clone (`Arc`-backed) so every clone of [`crate::state::AppState`]
/// shares one reload queue per process.
#[derive(Clone)]
pub struct OrchestratorReloader(Arc<Inner>);

impl OrchestratorReloader {
    /// Build a production reloader backed by `dagster` using
    /// [`DEFAULT_DEBOUNCE`].
    #[must_use]
    pub fn new(dagster: Arc<DgClient>) -> Self {
        Self::with_dagster_and_debounce(dagster, DEFAULT_DEBOUNCE)
    }

    /// Build a reloader backed by `dagster` with an explicit debounce duration.
    #[must_use]
    pub fn with_dagster_and_debounce(dagster: Arc<DgClient>, debounce: Duration) -> Self {
        Self::with_runner(debounce, move || {
            let dagster = Arc::clone(&dagster);
            Box::pin(async move { run_dagster_reload(&dagster).await })
        })
    }

    /// Build a reloader with a custom async runner closure (primarily for
    /// deterministic unit tests without sleeping real minutes).
    #[must_use]
    pub fn with_runner<F>(debounce: Duration, runner: F) -> Self
    where
        F: Fn() -> ReloadFuture + Send + Sync + 'static,
    {
        let (completed_tx, _rx) = watch::channel(CompletedReload::default());
        Self(Arc::new(Inner {
            debounce,
            runner: Arc::new(runner),
            state: Mutex::new(ReloaderState::default()),
            completed_tx,
        }))
    }

    /// Request a coalesced background reload without blocking the caller.
    ///
    /// Safe to call from any handler after committing a pipeline write: if a
    /// reload is already debouncing, this request folds into it; if one is
    /// already in flight, at most one trailing reload will run once it
    /// finishes.
    pub fn request_reload(&self) {
        let _ = self.enqueue_reload();
    }

    /// Request a background reload only if no reload is currently active
    /// (debouncing or in flight) and no reload completed within `cooldown`.
    ///
    /// Used by the periodic drift reconciler so a 60 s tick that overlaps an
    /// active write reload or lands immediately after one completes does not
    /// queue a redundant trailing reload.
    ///
    /// Returns `true` when a reload was scheduled, or `false` when skipped.
    #[must_use]
    pub fn request_reload_if_idle(&self, cooldown: Duration) -> bool {
        let mut state = self
            .0
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.worker_active {
            return false;
        }
        if !cooldown.is_zero()
            && state
                .last_completed_at
                .is_some_and(|ts| ts.elapsed() < cooldown)
        {
            return false;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(
                "orchestrator reloader: no Tokio runtime available to schedule idle reload"
            );
            return false;
        };
        state.requested_gen = state.requested_gen.saturating_add(1);
        state.worker_active = true;
        drop(state);
        handle.spawn(run_worker(Arc::clone(&self.0)));
        true
    }

    /// Request a reload (coalescing with any pending/in-flight reload) and
    /// wait up to `deadline` for a reload that starts *after* this call's
    /// request to finish.
    ///
    /// If a reload was already in flight before this call arrived, this waits
    /// for the trailing reload so the caller only sees `Ok(())` once `Dagster`
    /// has reloaded after the caller's latest write.
    ///
    /// # Errors
    ///
    /// - [`ReloadWaitError::TimedOut`] if `deadline` elapses before the
    ///   covering reload finishes.
    /// - [`ReloadWaitError::Failed`] if the covering reload fails or is
    ///   refused by `Dagster`.
    /// - [`ReloadWaitError::Unavailable`] if no `Tokio` runtime is active.
    pub async fn reload_and_wait(&self, deadline: Duration) -> Result<(), ReloadWaitError> {
        let mut rx = self.0.completed_tx.subscribe();
        let Some(target_gen) = self.enqueue_reload() else {
            return Err(ReloadWaitError::Unavailable);
        };
        let wait = rx.wait_for(|done| done.covered_gen >= target_gen);
        match tokio::time::timeout(deadline, wait).await {
            Ok(Ok(done)) => {
                if done.succeeded {
                    Ok(())
                } else {
                    Err(ReloadWaitError::Failed)
                }
            }
            Ok(Err(_)) => Err(ReloadWaitError::Unavailable),
            Err(_) => Err(ReloadWaitError::TimedOut),
        }
    }

    /// Bump `requested_gen` and ensure a worker task is running, returning the
    /// assigned generation or `None` if no `Tokio` runtime is available.
    fn enqueue_reload(&self) -> Option<u64> {
        let mut state = self
            .0
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let spawn_handle = if state.worker_active {
            None
        } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
            Some(handle)
        } else {
            tracing::warn!("orchestrator reloader: no Tokio runtime available to schedule reload");
            return None;
        };
        state.requested_gen = state.requested_gen.saturating_add(1);
        let assigned = state.requested_gen;
        if let Some(handle) = spawn_handle {
            state.worker_active = true;
            drop(state);
            handle.spawn(run_worker(Arc::clone(&self.0)));
        }
        Some(assigned)
    }
}

async fn run_worker(inner: Arc<Inner>) {
    let mut worker_guard = WorkerGuard {
        inner: Arc::clone(&inner),
        active: true,
    };

    loop {
        if !inner.debounce.is_zero() {
            tokio::time::sleep(inner.debounce).await;
        }

        let target_gen = {
            let state = inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.requested_gen
        };

        let succeeded = (inner.runner)().await;

        let should_continue = {
            let mut state = inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.last_completed_at = Some(Instant::now());
            let _ = inner.completed_tx.send(CompletedReload {
                covered_gen: target_gen,
                succeeded,
            });
            if state.requested_gen > target_gen {
                true
            } else {
                state.worker_active = false;
                worker_guard.active = false;
                false
            }
        };

        if !should_continue {
            break;
        }
    }
}

/// Execute one `Dagster` code-location reload and log failures server-side
/// without ever surfacing upstream prose to callers (`AGENTS.md` principle 4).
async fn run_dagster_reload(dagster: &DgClient) -> bool {
    match dagster.reload_location().await {
        Ok(outcome) => match outcome.error {
            None => true,
            Some(err) => {
                tracing::warn!(%err, "authored pipelines: orchestrator reload was refused");
                false
            }
        },
        Err(err) => {
            tracing::warn!(%err, "authored pipelines: orchestrator unreachable for reload");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use tokio::sync::Notify;

    use super::*;

    /// Fifty concurrent writes arriving in one burst within the debounce
    /// window coalesce into exactly 1 reload.
    #[tokio::test]
    async fn fifty_concurrent_writes_in_one_burst_trigger_one_reload() {
        let calls = Arc::new(AtomicUsize::new(0));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_concurrent = Arc::new(AtomicUsize::new(0));

        let reloader = OrchestratorReloader::with_runner(Duration::from_millis(60), {
            let calls = Arc::clone(&calls);
            let in_flight = Arc::clone(&in_flight);
            let max_concurrent = Arc::clone(&max_concurrent);
            move || {
                let calls = Arc::clone(&calls);
                let in_flight = Arc::clone(&in_flight);
                let max_concurrent = Arc::clone(&max_concurrent);
                Box::pin(async move {
                    let current = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    max_concurrent.fetch_max(current, Ordering::SeqCst);
                    calls.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    true
                })
            }
        });

        let mut tasks = Vec::new();
        for _ in 0..50 {
            let r = reloader.clone();
            tasks.push(tokio::spawn(async move {
                r.request_reload();
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }

        // Wait for the debounced reload to finish.
        tokio::time::sleep(Duration::from_millis(160)).await;

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            max_concurrent.load(Ordering::SeqCst),
            1,
            "reloads must stay strictly single-flight"
        );
    }

    /// When reload #1 is already in flight and 49 more concurrent writes
    /// arrive, they coalesce into exactly 1 trailing reload (2 reloads total)
    /// and reload #2 observes the latest state.
    #[tokio::test]
    async fn fifty_writes_spanning_inflight_reload_trigger_at_most_two_reloads() {
        let calls = Arc::new(AtomicUsize::new(0));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_concurrent = Arc::new(AtomicUsize::new(0));
        let latest_written_version = Arc::new(AtomicUsize::new(0));
        let last_observed_version = Arc::new(AtomicUsize::new(0));

        let first_started = Arc::new(Notify::new());
        let release_first = Arc::new(Notify::new());
        let second_finished = Arc::new(Notify::new());

        let reloader = OrchestratorReloader::with_runner(Duration::from_millis(30), {
            let calls = Arc::clone(&calls);
            let in_flight = Arc::clone(&in_flight);
            let max_concurrent = Arc::clone(&max_concurrent);
            let latest_written_version = Arc::clone(&latest_written_version);
            let last_observed_version = Arc::clone(&last_observed_version);
            let first_started = Arc::clone(&first_started);
            let release_first = Arc::clone(&release_first);
            let second_finished = Arc::clone(&second_finished);
            move || {
                let calls = Arc::clone(&calls);
                let in_flight = Arc::clone(&in_flight);
                let max_concurrent = Arc::clone(&max_concurrent);
                let latest_written_version = Arc::clone(&latest_written_version);
                let last_observed_version = Arc::clone(&last_observed_version);
                let first_started = Arc::clone(&first_started);
                let release_first = Arc::clone(&release_first);
                let second_finished = Arc::clone(&second_finished);
                Box::pin(async move {
                    let current = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    max_concurrent.fetch_max(current, Ordering::SeqCst);
                    let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    let observed = latest_written_version.load(Ordering::SeqCst);
                    last_observed_version.store(observed, Ordering::SeqCst);
                    if n == 1 {
                        first_started.notify_one();
                        release_first.notified().await;
                    }
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    if n == 2 {
                        second_finished.notify_one();
                    }
                    true
                })
            }
        });

        // Write #1 starts reload #1.
        latest_written_version.store(1, Ordering::SeqCst);
        reloader.request_reload();
        first_started.notified().await;

        // While reload #1 is in flight, fire 49 concurrent writes.
        let mut tasks = Vec::new();
        for version in 2..=50 {
            let r = reloader.clone();
            let v = Arc::clone(&latest_written_version);
            tasks.push(tokio::spawn(async move {
                v.fetch_max(version, Ordering::SeqCst);
                r.request_reload();
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }

        // Release reload #1 and wait for trailing reload #2.
        release_first.notify_one();
        tokio::time::timeout(Duration::from_secs(2), second_finished.notified())
            .await
            .expect("trailing reload should complete");

        // Give a brief window to ensure no 3rd reload fires.
        tokio::time::sleep(Duration::from_millis(80)).await;

        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(max_concurrent.load(Ordering::SeqCst), 1);
        assert_eq!(
            last_observed_version.load(Ordering::SeqCst),
            50,
            "trailing reload must observe the latest state written mid-reload"
        );
    }

    /// `reload_and_wait` waits for a reload that starts *after* its request
    /// (not one already in flight beforehand) and returns `Ok(())` when that
    /// reload succeeds.
    #[tokio::test]
    async fn reload_and_wait_waits_for_covering_reload_and_returns_success() {
        let calls = Arc::new(AtomicUsize::new(0));
        let first_started = Arc::new(Notify::new());
        let release_first = Arc::new(Notify::new());

        let reloader = OrchestratorReloader::with_runner(Duration::from_millis(20), {
            let calls = Arc::clone(&calls);
            let first_started = Arc::clone(&first_started);
            let release_first = Arc::clone(&release_first);
            move || {
                let calls = Arc::clone(&calls);
                let first_started = Arc::clone(&first_started);
                let release_first = Arc::clone(&release_first);
                Box::pin(async move {
                    let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if n == 1 {
                        first_started.notify_one();
                        release_first.notified().await;
                    }
                    true
                })
            }
        });

        // Start reload #1 before `reload_and_wait` is called.
        reloader.request_reload();
        first_started.notified().await;

        let waiter = {
            let r = reloader.clone();
            tokio::spawn(async move { r.reload_and_wait(Duration::from_secs(2)).await })
        };

        // Yield so `reload_and_wait` registers its generation while reload #1 is active.
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!waiter.is_finished());

        // Finishing reload #1 triggers reload #2 which satisfies `reload_and_wait`.
        release_first.notify_one();
        let res = waiter.await.unwrap();
        assert_eq!(res, Ok(()));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    /// When a reload exceeds the caller's deadline, `reload_and_wait` returns
    /// `ReloadWaitError::TimedOut` cleanly without wedging subsequent reloads.
    #[tokio::test]
    async fn reload_and_wait_returns_timeout_without_wedging_reloader() {
        let calls = Arc::new(AtomicUsize::new(0));
        let first_started = Arc::new(Notify::new());
        let release_first = Arc::new(Notify::new());

        let reloader = OrchestratorReloader::with_runner(Duration::from_millis(10), {
            let calls = Arc::clone(&calls);
            let first_started = Arc::clone(&first_started);
            let release_first = Arc::clone(&release_first);
            move || {
                let calls = Arc::clone(&calls);
                let first_started = Arc::clone(&first_started);
                let release_first = Arc::clone(&release_first);
                Box::pin(async move {
                    let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if n == 1 {
                        first_started.notify_one();
                        release_first.notified().await;
                    }
                    true
                })
            }
        });

        let err = reloader
            .reload_and_wait(Duration::from_millis(60))
            .await
            .unwrap_err();
        assert_eq!(err, ReloadWaitError::TimedOut);

        // Wait until reload #1 is guaranteed in flight so it cannot coalesce
        // with the follow-up request under heavy scheduler contention.
        tokio::time::timeout(Duration::from_secs(2), first_started.notified())
            .await
            .expect("stalled reload #1 should enter runner");

        // Once the stalled reload #1 finally completes, subsequent requests succeed.
        release_first.notify_one();
        let ok = reloader.reload_and_wait(Duration::from_secs(2)).await;
        assert_eq!(ok, Ok(()));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    /// A failing reload does not wedge single-flight state; subsequent
    /// requests still execute and succeed.
    #[tokio::test]
    async fn failed_reload_does_not_wedge_subsequent_requests() {
        let should_succeed = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicUsize::new(0));

        let reloader = OrchestratorReloader::with_runner(Duration::from_millis(10), {
            let should_succeed = Arc::clone(&should_succeed);
            let calls = Arc::clone(&calls);
            move || {
                let should_succeed = Arc::clone(&should_succeed);
                let calls = Arc::clone(&calls);
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    should_succeed.load(Ordering::SeqCst)
                })
            }
        });

        let first = reloader.reload_and_wait(Duration::from_secs(2)).await;
        assert_eq!(first, Err(ReloadWaitError::Failed));

        should_succeed.store(true, Ordering::SeqCst);
        let second = reloader.reload_and_wait(Duration::from_secs(2)).await;
        assert_eq!(second, Ok(()));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    /// `request_reload_if_idle` skips scheduling while a reload is in flight
    /// or within the cooldown window after completion, and schedules once the
    /// cooldown expires.
    #[tokio::test]
    async fn request_reload_if_idle_respects_inflight_and_cooldown() {
        let calls = Arc::new(AtomicUsize::new(0));
        let first_done = Arc::new(Notify::new());
        let second_done = Arc::new(Notify::new());
        let cooldown = Duration::from_millis(250);

        let reloader = OrchestratorReloader::with_runner(Duration::from_millis(10), {
            let calls = Arc::clone(&calls);
            let first_done = Arc::clone(&first_done);
            let second_done = Arc::clone(&second_done);
            move || {
                let calls = Arc::clone(&calls);
                let first_done = Arc::clone(&first_done);
                let second_done = Arc::clone(&second_done);
                Box::pin(async move {
                    let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    if n == 1 {
                        first_done.notify_one();
                    } else if n == 2 {
                        second_done.notify_one();
                    }
                    true
                })
            }
        });

        assert!(reloader.request_reload_if_idle(cooldown));
        // Immediately while active -> skipped.
        assert!(!reloader.request_reload_if_idle(cooldown));

        // Wait for reload #1 to finish; still well inside the 250ms cooldown.
        tokio::time::timeout(Duration::from_secs(2), first_done.notified())
            .await
            .expect("first reload should complete");
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!reloader.request_reload_if_idle(cooldown));

        // Once cooldown passes, schedules reload #2 cleanly.
        tokio::time::sleep(Duration::from_millis(280)).await;
        assert!(reloader.request_reload_if_idle(cooldown));
        tokio::time::timeout(Duration::from_secs(2), second_done.notified())
            .await
            .expect("second reload should complete");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}
