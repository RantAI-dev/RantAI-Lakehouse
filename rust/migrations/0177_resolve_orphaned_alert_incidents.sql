-- BI-74 (`LH-BI-19-03`, QA 2026-12-09): close the open alert incidents the
-- old rule-change/delete path left behind.
--
-- Before this fix `routes/alerts.rs::forget_state` dropped a rule's
-- `alert_rule_state` row when its line was edited or the rule was deleted,
-- but left its open `alert_instance` rows open. The next check then started
-- from `ok`, saw no crossing back, and never resolved them. The API now
-- resolves the rule's open incidents inside `forget_state` with a fixed note
-- saying the rule changed or was deleted; this migration closes the rows
-- already left behind by the old behaviour.
--
-- ── Why the predicate uses `alert_rule_state` ─────────────────────────────
--
-- `alert_instance.rule_id` names a row in ClickHouse's `console.alert_rule`
-- (`0038_alert_instance_rule_link.sql`), so there is no foreign key and a
-- Postgres migration cannot ask ClickHouse whether the rule still exists.
-- A threshold or freshness incident is only written after `settle` claimed
-- the rule's `alert_rule_state` row, and its `source` is one of the two
-- `fired_source` labels below; its state row is deleted only by
-- `forget_state`. So an open instance of those sources with no state row was
-- left behind by that path. Event-driven incidents (`Connector runs`,
-- `File uploads`, `Data quality`, `Change capture`, ...) never have a state
-- row, so they are deliberately left untouched.
--
-- Idempotent: only non-resolved rows are updated, and once resolved the
-- migration matches nothing on a re-run. The note names both causes because
-- this cleanup cannot tell an edit from a delete, and it deliberately does
-- not claim "The value is back within the line." — nobody measured that.
UPDATE alert_instance AS ai
SET status = 'resolved',
    resolved_at = now(),
    resolution_note = 'Closed because the alert rule was changed or deleted.'
WHERE ai.status <> 'resolved'
  AND ai.rule_id IS NOT NULL
  AND ai.source IN ('Alert rules', 'Freshness monitoring')
  AND NOT EXISTS (
      SELECT 1
      FROM alert_rule_state AS state
      WHERE state.rule_id = ai.rule_id
  );
