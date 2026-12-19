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

Round 1 (planner, Opus, 2026-12-17, head `2498c13b1`). Read only; CI on PR #865 is the
build and test run (owner rule: no cargo, bun or pytest on this machine).

- **SHOULD-FIX 1 (fixed in `a5caa7358`).** `src/features/connectors/connector-ingest-panel.tsx:1931-1935`:
  the attempt row still shows only `a.table` (text and `title`). For `LH-SRC-10-51`
  (`qa.qa_orders` into four Bronze tables) the list shows four rows that all read
  `qa.qa_orders · attempt 1`, which is the confusion SRC-70 is for. Handoff deviation 1
  left this to the planner. Decision: when `a.target` is not empty the row shows
  `<table> → <target>` (and the same in `title`); with an empty target it stays as it is.
  Add a console test with two targets of one source object that asserts both rows and
  their targets.
- **SHOULD-FIX 2 (fixed in `22caf55a6`).** `rust/migrations/0175_connector_run_attempt_target.sql`: after
  0175 the old API's `ON CONFLICT (run_id, table_name, attempt)` matches no unique index,
  so an API older than this branch (a container still up during recreation, or a rollback
  past 0175) answers 500 to every attempt report and those runs lose their attempt rows.
  Accepted: migrations only go forward and the deploy recreates the API right after
  `migrate`. The migration header must say so (one sentence: a rollback of the API past
  0175 loses attempt reports). The migration is not applied anywhere yet, so the header
  may still change.
- **Nit (accepted, no change).** CDC attempt lines now read "table X into Y" (D3/D5).

Checked and correct: 0175 is free and has a why-header; `connector_run_attempt_pkey` is
the name Postgres gave 0072's unnamed key; existing rows get `''` and stay unique; every
writer (`ingest_factory.py` per object, the Kafka path without a target, `cdc_apply.py`)
is covered and an older orchestrator without `target` still works; rows loaded sums per
target with no double count; retention is unaffected; `AttemptRecord` camelCase matches
`ConnectorRunAttempt.target`; no route changed; no test weakened.

Round 2 (planner, 2026-12-17, head `14086c28f`): both fixes read. The attempt row and
its `title` show `<table> → <target>` only for a non-empty target, and the new console
test covers two targets of one object; the 0175 header change is comment only. No open
`BLOCKER` or `SHOULD-FIX`. Review closed; CI on the PR verifies the build and tests.

Staging retest (planner, 2026-12-17, build `e43a0c72`, after merge as #865): `LH-SRC-10-51` Pass. Run `d7dd6e19` logged one line per Bronze table (107, 2, 2, 107) and rows loaded 218.

## Handoff

Developer: Sonnet. Nothing was built or tested locally (owner rule: no cargo, bun,
pytest, rustfmt). Every check below is *not verified locally*; CI on PR #865 is the
verification, including `cargo fmt --check` and `clippy -D warnings`, which were
only followed by hand.

**Commits**

- `5852dcb86` SRC-70 fix(store): an attempt is keyed by its Bronze table too, so every target's line and rows are kept
- `0e04e0f47` SRC-70 fix(api): the attempt report carries its Bronze table, and the run log returns it
- `bc9ea6645` SRC-70 fix(dagster): every attempt report names the Bronze table it loaded

**Files changed**

- Store: `rust/migrations/0175_connector_run_attempt_target.sql` (new),
  `rust/crates/lakehouse-store/src/connector_run.rs`,
  `rust/crates/lakehouse-store/tests/connector_run.rs`.
- API: `rust/crates/lakehouse-api/src/routes/connector_runs.rs` (body, route, one new inline test).
- Console: `src/services/contracts/connectors.ts`,
  `src/features/connectors/connector-ingest-panel.tsx`,
  `src/features/connectors/connector-ingest-panel.test.tsx`.
- Dagster: `run_reports.py`, `ingest_factory.py`, `cdc_apply.py`, `conftest.py`,
  `test_run_reports.py`, `test_ingest_run_reports.py`, `test_cdc_apply.py`
  (all under `dagster/dispar_orchestrate/`).

**What each task did**

- Migration 0175: `ADD COLUMN IF NOT EXISTS target TEXT NOT NULL DEFAULT ''`, then
  `DROP CONSTRAINT IF EXISTS connector_run_attempt_pkey` and re-add it as
  `(run_id, table_name, target, attempt)`. `connector_run_attempt_pkey` is the name
  Postgres gave the unnamed PK of `0072`. The retention DELETE (`started_at < $1`) and
  the totals subselects do not name the key; the only `ON CONFLICT (run_id, table_name,
  attempt)` in the repo was in `record_attempt` and is updated. The other
  `ON CONFLICT (run_id, kind)` hits are unrelated tables.
- `record_attempt`: `AttemptReport.target`, insert and conflict key, a `table_label`
  helper for the line text (D3: "table X into T" with a target, today's text without),
  also used in the retry-wait line. The helper kept the function under 100 lines.
- Attempts read: `AttemptRecord.target`, ordered by `table_name, target, attempt` (D6).
- API: `AttemptBody.target: Option<String>` (`#[serde(default)]`); absent or empty is
  stored as `''`, a non-empty one goes through `check_name` (D2).

**Callers and tests updated**

- `AttemptReport` literals in `lakehouse-store/tests/connector_run.rs`: the `failed`
  helper, `second`, and the `attempt` in the retention test (`target: ""`). The other
  test uses build on `..failed(..)`. The only non-test caller is the API route.
- New store tests: `two_targets_of_one_object_are_two_attempts_and_their_rows_add_up`
  (two rows, two lines, rows 206, repeat returns `false`) and
  `an_attempt_without_a_target_keeps_the_old_line_text`.
- New API test: `two_targets_of_one_object_are_both_recorded_in_the_run_log`.
- Console fixtures: every run-log attempt literal in `connector-ingest-panel.test.tsx`
  got `target: ""` (6 object literals and the `attempt()` helper).
- Dagster: the fake reporter in `conftest.py` takes `target=None` and records `"target"`.
  Tests that assert its dict read keys, not the whole dict, so none needed a change.
  The run-log test double `_Reporter` in `test_cdc_apply.py` is generic.
  New tests: `test_an_attempt_carries_its_bronze_table_only_when_it_has_one`,
  `test_two_objects_sharing_a_name_report_each_attempt_with_its_own_target`,
  `test_a_change_capture_attempt_names_the_bronze_table_it_applied_to`.

**D5, CDC path.** `cdc_apply.run_connector` has the Bronze table at hand
(`ApplyTarget.table`, from the object's `target`), so its three `reporter.attempt` calls
send `target=target.table`. The `table=` value there stays `target.name` (the object).

**sqlx offline data.** None involved. All `connector_run*` queries are runtime
`sqlx::query` / `query_as` strings, and the repo has no `.sqlx` directory, so CI needs
nothing regenerated.

**Deviations and things to look at in review**

1. Plan task 2 said no screen change. The attempts list in `connector-ingest-panel.tsx`
   used `key={`${a.table}-${a.attempt}`}`, which would be a duplicate React key for two
   targets of one object. The key now includes `a.target`. The attempt row still
   displays only `a.table`; the target is visible in the log lines. Showing the target
   on the attempt row is left to the planner.
2. The plan's "single-object path at `:1682-1699`" is the Kafka stream path
   (`_table_label(connector)`, one report per connector, no object). It has no object
   target, so it sends none (it is stored as `''`).
3. Layout of the long `reporter.attempt(...)` calls in `cdc_apply.py` follows the
   file's existing hand style (it has no formatter run on it).
4. Rust formatting is by hand. The riskiest spots for `cargo fmt --check` are the new
   tests in `lakehouse-store/tests/connector_run.rs` and the `loaded<'a>(..)` signature
   (99 columns).


### Round 1 fixes

Developer: Sonnet. *Not verified locally (CI verifies).*

- `a5caa7358` SRC-70 fix(console): the attempt row names its Bronze table. SHOULD-FIX 1:
  the row and its `title` read `<table> → <target>` when the target is not empty, and are
  unchanged with an empty one. New test in `connector-ingest-panel.test.tsx` with two
  targets of `qa.qa_orders` (`qa_orders_append`, `qa_orders_replace`).
- `22caf55a6` SRC-70 docs(migration): 0175 header says an older API loses attempt reports.
  SHOULD-FIX 2: one sentence added to the why-header; comment only, no SQL changed.
