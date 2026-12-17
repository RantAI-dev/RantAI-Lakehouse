-- SRC-70 (docs/superpowers/plans/2026-12-17-src-70-run-log-per-target.md,
-- decision D1): an attempt is keyed by the Bronze table it loaded too, not
-- only by the source object.
--
-- ── Why ───────────────────────────────────────────────────────────────
--
-- QA `LH-SRC-10-51`: a connector can load one source object into several
-- Bronze tables (`qa.qa_orders` into four, one per load mode). `0072` keyed an
-- attempt by `(run_id, table_name, attempt)` with `table_name` the source
-- object, so the second, third and fourth targets' reports were taken as
-- repeats of the first and dropped by `ON CONFLICT DO NOTHING`: the run log
-- showed one line and the run's "rows loaded" counted one table.
--
-- ── What changes ──────────────────────────────────────────────────────
--
-- `target` is the Bronze table's name. Rows written before this migration
-- (and reports from an orchestrator that does not send a target yet) keep
-- `''`, which is exactly their old meaning: the one report of their object.
-- The primary key becomes `(run_id, table_name, target, attempt)`; the
-- store's `ON CONFLICT` follows it (`connector_run::record_attempt`). The
-- retention DELETE (`started_at < cutoff`) and the totals' subselects do not
-- name the key and need no change.
--
-- An API older than this migration (a container still running during the
-- recreation, or a rollback of the API past 0175) has an `ON CONFLICT
-- (run_id, table_name, attempt)` that no longer matches a unique index, so
-- its attempt reports fail; migrations here only go forward and the deploy
-- recreates the API right after `migrate` (PR #865 review SHOULD-FIX 2).
--
-- ── Why DROP+ADD the primary key ──────────────────────────────────────
--
-- Postgres cannot widen a primary key in place. The old one has the name
-- Postgres gave it in `0072` (`connector_run_attempt_pkey`, no explicit
-- name there). Both statements are re-runnable: the column is added only if
-- missing, the constraint dropped only if present, and re-added under the
-- same name. The default is applied to existing rows by ADD COLUMN, so no
-- row is ever without a target and the new key cannot collide.
ALTER TABLE connector_run_attempt ADD COLUMN IF NOT EXISTS target TEXT NOT NULL DEFAULT '';
ALTER TABLE connector_run_attempt DROP CONSTRAINT IF EXISTS connector_run_attempt_pkey;
ALTER TABLE connector_run_attempt
    ADD CONSTRAINT connector_run_attempt_pkey
    PRIMARY KEY (run_id, table_name, target, attempt);
