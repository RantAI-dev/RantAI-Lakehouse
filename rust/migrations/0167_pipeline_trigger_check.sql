-- BLD-24 (Track D PR D4b — `LH-EXTRA-16`): record per-pipeline trigger tick
-- outcomes emitted by the consolidated `authored_dependency_sensor` and
-- `authored_chain_sensor` (`POST /api/pipelines/runnable/trigger-checks`).
--
-- ── Why ───────────────────────────────────────────────────────────────
--
-- Before `BLD-24` Part 2, `authored_factory.py` and `reupload_chain.py`
-- emitted one `authored__<id>_after` sensor and one `authored__<id>_chain`
-- sensor per pipeline (`O(N)` sensors in the Dagster code location). The
-- schedule-ticks route (`GET /api/pipelines/{id}/schedule-ticks`) queried
-- Dagster's per-pipeline `authored__<id>_after` sensor ticks directly so the
-- console and `ops/g7/g7_pipeline_test.py` (`_dependency_sensor_has_ticked`)
-- could see why a pipeline waited or when its dependency sensor evaluated.
--
-- Consolidating all dependency triggers into ONE `authored_dependency_sensor`
-- and all re-upload chains into ONE `authored_chain_sensor` keeps the total
-- authored sensor count constant (3 across the entire fleet: lag, dependency,
-- chain) regardless of N. Because Dagster's sensor tick log is now shared
-- across the fleet, each consolidated sensor batch-posts per-pipeline tick
-- summaries to `POST /api/pipelines/runnable/trigger-checks` and `GET
-- /api/pipelines/{id}/schedule-ticks` merges this table into its response
-- with the exact same JSON shape (`kind: "sensor"`).
--
-- Per Track D decision 3, per-pipeline Dagster sensor tick history from
-- before cutover is not migrated; new per-pipeline history starts here.
--
-- ── Retention ─────────────────────────────────────────────────────────
--
-- `lakehouse_store::pipelines::record_pipeline_trigger_checks` retains at
-- most the newest 50 rows per `(pipeline_id, sensor_kind)` on every batched
-- insert and prunes older rows in the same transaction, keeping the table
-- bounded and fast without a separate cleanup job. `ON DELETE CASCADE`
-- cleans up rows automatically when a pipeline is deleted.
CREATE TABLE pipeline_trigger_check (
    id BIGSERIAL PRIMARY KEY,
    pipeline_id TEXT NOT NULL REFERENCES pipeline_definition(id) ON DELETE CASCADE,
    sensor_kind TEXT NOT NULL CHECK (sensor_kind IN ('dependency', 'chain')),
    status TEXT NOT NULL CHECK (status IN ('SKIPPED', 'SUCCESS', 'FAILURE', 'STARTED')),
    checked_at TIMESTAMPTZ NOT NULL,
    run_id TEXT,
    skip_reason TEXT
);

CREATE INDEX pipeline_trigger_check_pipeline_checked_idx
    ON pipeline_trigger_check (pipeline_id, checked_at DESC, id DESC);

CREATE INDEX pipeline_trigger_check_retention_idx
    ON pipeline_trigger_check (pipeline_id, sensor_kind, checked_at DESC, id DESC);
