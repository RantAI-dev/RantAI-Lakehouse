-- SRC-53 (docs/superpowers/plans/2026-12-14-src-51-cdc-qa-findings.md decisions
-- 4a and 8; QA `LH-SRC-4-16`, `-17`, `-19`): with the source unreachable, a
-- change-capture connector with nothing waiting on its topics read `up to
-- date` for as long as `Kafka Connect` said `running`. An empty topic does not
-- show that anything still looks at the source; `Debezium`'s heartbeat does.
--
-- `capture_heartbeat_at`: the newest heartbeat the orchestrator has read for
-- the connector. It only moves forward.
-- `capture_heartbeat_read_at`: when the orchestrator last read one. The API
-- says "no sign of life from the source" only while this is recent, so an
-- orchestrator that cannot read is never reported as a silent source.
-- `capture_resumed_at`: when a pause of the connector last ended. A heartbeat
-- is not expected during a pause, so its age is counted from here.
--
-- All three stay NULL until there is something to say: a connector with no
-- heartbeat behaves as before. Additive; never edited once applied.

ALTER TABLE connector
    ADD COLUMN IF NOT EXISTS capture_heartbeat_at TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS capture_heartbeat_read_at TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS capture_resumed_at TIMESTAMPTZ;
