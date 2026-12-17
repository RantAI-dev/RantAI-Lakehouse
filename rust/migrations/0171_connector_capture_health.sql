-- SRC-54 (docs/superpowers/plans/2026-12-14-src-51-cdc-qa-findings.md decision
-- 5; QA `LH-SRC-4-03`, `-12`): a connector whose capture was `failed` kept the
-- badge `healthy`, because only connection tests and run reports moved
-- `connector.health`.
--
-- `capture_marked_unhealthy` records that the capture itself set the connector
-- `unhealthy`, so a capture running again puts back `healthy` only what the
-- capture changed. Every other writer of `health` (a connection test, a run
-- report, a resume) clears it (`lakehouse-store` `connectors.rs`): a failed
-- connection test is never overwritten by a running capture.
--
-- Additive; never edited once applied.

ALTER TABLE connector
    ADD COLUMN IF NOT EXISTS capture_marked_unhealthy BOOLEAN NOT NULL DEFAULT FALSE;
