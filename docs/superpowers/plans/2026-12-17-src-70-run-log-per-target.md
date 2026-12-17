# SRC-70: a connector run reports every Bronze table, not one line per source object

Backlog `SRC-70` (P2). QA `LH-SRC-10-51` (Minor, retest 2026-11-13; seen again
2026-12-17). Planner: Opus, 2026-12-17. Base: `origin/main` `9995e3087`. Anchors
verified at that commit. Branch `fix/src-70-run-log-per-target`.

## The finding

A connector can load one source object into several Bronze tables (QA case: `qa.qa_orders`
into four tables, one per load mode). The run's log shows a single line, "table
qa.qa_orders, attempt 1: loaded 106 rows", and the run's "rows loaded" counts one table.
Seen on staging 2026-12-17: alfamei POS run `b64f52cd` loaded `public.kasir` into two
tables and logged one line. Rows loaded was 1063, which is the six other tables without
the second 8.

## Cause

- Dagster reports each attempt with `table = obj["name"]`, the source object
  (`dagster/dispar_orchestrate/ingest_factory.py:1736-1757`, `_report_attempt`; also the
  single-object path at `:1682-1699`).
- The store keys an attempt by `(run_id, table_name, attempt)`:
  - the primary key is in `rust/migrations/0072_connector_run_record.sql:64-74`;
  - the insert is `ON CONFLICT (run_id, table_name, attempt) DO NOTHING` at
    `rust/crates/lakehouse-store/src/connector_run.rs:469-475`.
- So the second, third and fourth targets' reports are taken as repeats of the first. Their
  log lines are never written, and their rows never reach the run's total (`:526-533`).

## Decisions (planner)

- **D1. An attempt is keyed by its Bronze table too.**
  - Migration `0175`: add `target TEXT NOT NULL DEFAULT ''` to `connector_run_attempt`.
  - Replace the primary key with `(run_id, table_name, target, attempt)`.
  - Old rows keep `''` and their meaning: each was the one report of its object.
  - The migration header says why, and it is never edited once applied.
- **D2. The report carries the target.**
  - `AttemptBody` gets an optional `target` (camelCase `target`, same length check as
    `table`, `#[serde(default)]`).
  - `AttemptReport` gets `target: &str`. An absent `target` is stored as `''`, so an older
    orchestrator still works (fail-safe, no 400).
  - The dedupe of a repeated report (a sensor retry) still holds, now per target.
- **D3. The log line names the table when there is one.**
  - With a target: "table qa.qa_orders into qa_src10_append_1106, attempt 1: loaded 106
    rows in 21 s", and likewise for the failed line and the retry-wait line.
  - Without a target the text is exactly today's. Existing assertions stay, and a test
    covers the new text.
- **D4. Rows loaded is the sum over every target's succeeded attempts.** The `UPDATE … SUM`
  at `connector_run.rs:526-533` needs no change once each target's row is stored. A test
  proves the sum.
- **D5. Dagster sends `target` on every attempt of a SQL, file or API table.** This is
  `obj["target"]` in `_report_attempt` and in the single-object path. The CDC path
  (`cdc_apply.py:859-876`) reports per object and has one target per object; it sends its
  target too if it has one at hand, and otherwise leaves it out (say which in the handoff).
  `run_reports.RunReporter.attempt` gets a keyword `target: str | None = None` and puts it in
  the payload only when set.
- **D6. The run log read returns the target.**
  - The attempts list (`connector_run.rs:975-1003`, the read behind
    `GET /api/connectors/{id}/runs/{runId}/log`) gets `target` (an empty string for old rows).
    It is sorted by `table_name, target, attempt`.
  - The console contract gets `target: string` beside `table` on an attempt, if the console
    reads attempts by field. The console shows the log lines, which already name the target
    (D3), so no screen changes.
- **D7. Out of scope.**
  - The other log events (`columns_left_out`, `schema_decision_pending`) still name the
    object.
  - The history table's decimal scale (a note in the QA record, not a finding).
  - Any change to how runs are started or which tables run.

## Tasks (one commit each, in this order; the Rust tasks sit together)

1. **Migration and store** (`lakehouse-store`):
   - `rust/migrations/0175_connector_run_attempt_target.sql` (D1).
   - `AttemptReport.target`, and the insert, conflict key and log lines (D3) in
     `record_attempt`.
   - The attempts read with `target` (D6).
   - Store tests:
     - two targets of one object in one run are two rows and two log lines, and the run's
       `rows_loaded` is their sum;
     - a repeat of the same `(object, target, attempt)` is still `false`;
     - an empty target keeps today's line text.
2. **API route** (`lakehouse-api`, `routes/connector_runs.rs:678-760`): `AttemptBody.target`
   (D2) is passed through. Route test: two attempt reports for one object with different
   targets are both `recorded: true`, and the run log has both lines. Add the console
   contract field if the attempts list is typed there (`src/`), with its test fixture.
3. **Dagster**: `run_reports.RunReporter.attempt(target=…)` and both `ingest_factory`
   report sites (D5); the CDC site per D5. Unit tests with the existing fake reporter in
   `conftest.py:33-46` (add `target` to its recorded dict): a connector whose two objects
   share a `name` with different `target`s reports two attempts with their own targets.
   Test names are full sentences.

## Verification

**No builds or tests on this VM** (owner rule): no cargo, no bun, no pytest. The developer
runs only `git` and reads and edits files, and writes Rust carefully for `cargo fmt --check`
and `clippy -D warnings`. That means `max_width` 100 and `fn_call_width` 60 (rustfmt
defaults), and a function past 100 lines is split, not `#[allow]`ed. CI on the PR is the
verification. The handoff says *not verified locally* for every check.

## Retest (planner, after merge and deploy)

`LH-SRC-10-51`: run `qa_src10_mysql` (four targets from `qa.qa_orders`). The log must show
four lines, one per table, and the run's rows loaded must be the four tables' sum.

## Review

(planner fills in)

## Handoff

(developer fills in)
