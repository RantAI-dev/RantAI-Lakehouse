-- BLD-24 (Track D PR D4a — `LH-BLD-1-12` & `LH-EXTRA-16`): record the outcome
-- of each consolidated batch target-lag check cycle (`POST
-- /api/pipelines/runnable/lag-checks`).
--
-- ── Why ───────────────────────────────────────────────────────────────
--
-- Before `BLD-24`, `authored_factory.py` emitted one `authored__<id>_lag`
-- `Dagster` sensor per time-lag pipeline and the single-threaded sensor daemon
-- evaluated them serially (`O(N)` HTTP ticks per cycle). Past a few dozen lag
-- pipelines a pipeline's check interval drifted past `STALE_AFTER_SECONDS`
-- (90 s, `BLD-2-AC5`) and its status flipped to `not_measured` even when the
-- stack was healthy.
--
-- Replacing per-pipeline `_lag` sensors with ONE `authored_lag_sensor` calling
-- `POST /api/pipelines/runnable/lag-checks` evaluates every active lag
-- pipeline under bounded concurrency (`K < max_conns`) and a wall-clock time
-- budget (20 s), oldest-checked first (`last_check_at ASC NULLS FIRST`). When
-- the fleet grows large enough that a tick hits its time budget with
-- `waiting_count > 0` pipelines left for the next cycle — or when the sensor
-- stops posting cycles for longer than 120 s while active lag pipelines exist
-- — the `Dagster` health probe (`health.rs`) reads this table and surfaces
-- `Degraded` with a fixed classified reason (`"lag checks behind: N waiting"`)
-- instead of silently letting freshness drift.
--
-- ── Retention ─────────────────────────────────────────────────────────
--
-- `lakehouse_store::pipelines::record_lag_check_cycle` prunes rows more than
-- 100 cycles behind the newly inserted `id`, keeping the table tiny and O(1)
-- to read without a separate cleanup job.
CREATE TABLE pipeline_lag_check_cycle (
    id BIGSERIAL PRIMARY KEY,
    started_at TIMESTAMPTZ NOT NULL,
    finished_at TIMESTAMPTZ NOT NULL,
    checked_count INTEGER NOT NULL CHECK (checked_count >= 0),
    waiting_count INTEGER NOT NULL CHECK (waiting_count >= 0),
    budget_exhausted BOOLEAN NOT NULL DEFAULT false
);

CREATE INDEX pipeline_lag_check_cycle_finished_at_idx
    ON pipeline_lag_check_cycle (finished_at DESC, id DESC);
