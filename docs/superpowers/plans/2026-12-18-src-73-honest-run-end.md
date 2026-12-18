# SRC-73: a run the orchestrator stopped is not "a table failed"

Backlog: `SRC-73` (P2, Task). QA case: `LH-SRC-6-53` (group C retest of
2026-12-17). Base: `origin/main` at `bb88857cf`. Branch:
`fix/src-73-honest-run-end`. One PR.

## What QA saw

On staging build `e43a0c72`, with the S3 source down, connector run
`c7190cdd` logged:

```
08:06:45  table qa_orders/qa_orders.csv into qa_src6_s3_orders, attempt 1: failed, the source did not answer in time
08:06:45  table qa_orders/qa_orders.csv into qa_src6_s3_orders: next attempt in 1 min
08:08:57  run ended: failed, a table failed
```

Attempt 2 never appears. Run `b9d1250f` shows the same thing: attempts
1–3, "next attempt in 15 min", and then "run ended: failed, a table failed"
3 minutes later.

## What the trace found (planner, 2026-12-18)

- **The retry works.** In `b9d1250f`, attempts 2 and 3 started after their
  60 s and 300 s waits (`ingest_factory.py`, `_fail_or_retry` →
  `RetryRequested`).
- **The orchestrator stopped both runs; the table did not.**
  - `b9d1250f` ended inside a staging deploy.
  - `c7190cdd` ended at 08:08:57, when no deploy was running. At 08:08:58 an
    unrelated scheduled run of a healthy connector also ended as FAILURE.
    Its last 2 tables never started, and its other 4 had loaded. Both runs
    lived in the same code-location process tree, which ended at that
    moment. Why it ended needs the staging host's container log. That
    belongs in a separate ops item and is not part of this plan.
- **The product bug.** Neither run reported its own end, so the record was
  closed from Dagster's final status. `close_run_record`
  (`rust/crates/lakehouse-api/src/routes/load_alerts.rs:246`) maps every
  `FAILURE` to `settle_run(.., false, ..)`, and `settle_run`
  (`rust/crates/lakehouse-store/src/connector_run.rs:724`) records it as
  `table_failed` / "a table failed". No table used up its attempts, so that
  reason is invented. Principle 2, "never fabricate", applies. `SRC-43` R2
  already made the same correction for a cancelled run
  (`settle_cancelled_run`, reason `other`).

## Decisions (made; not the developer's to change)

- **D1. The reason comes from the attempts the run reported.** A `FAILURE`
  settled from the orchestrator is `table_failed` only when the run has at
  least one attempt with `result = 'failed'` and `wait_seconds IS NULL`.
  Such an attempt is a table's final failure: its retries were used up, or
  its class is never retried.
- **D2. Otherwise the reason is `other`, with a last line that says what is
  known.** The status stays `failed`.
  - When a failed attempt announced a wait and no later attempt of the same
    `(table_name, target)` exists:
    `run ended: failed, the run stopped while a table waited for its next attempt`
  - Every other case, including no attempts at all or only succeeded
    attempts:
    `run ended: failed, the run stopped before every table finished; no table failed`
- **D3. No migration and no new reason word.** `other` is already in the
  `end_reason` CHECK (migrations `0072`, `0137`). The console already labels
  it ("The run ended for another reason."), and the log line carries the
  detail.
- **D4. Nothing else changes.**
  - The `timed_out` branch of `close_run_record` runs first, exactly as
    today.
  - `Success` → `completed`, and `Canceled` → `settle_cancelled_run`.
  - A run the orchestrator reports itself (`POST …/run-reports/{run}/end`)
    keeps the reason it sent.
  - The run still counts as a failed run for the health streak and the
    alerts: only the recorded reason and its line change.
- **D5. The read happens just before the end is written, not under the same
  lock.** By the time the settle runs, Dagster has already reported the run
  as ended, so no attempt report of that run is still expected. A late one
  in flight changes only which `other` line is written, never the status.
  Say this in a comment at the site.

## Anchors (verified at `bb88857cf`)

- `rust/crates/lakehouse-store/src/connector_run.rs`
  - `EndReason` and `phrase()`: lines 119–154.
  - `record_attempt`: line 462. The `connector_run_attempt` columns are
    `result` (`succeeded`|`failed`) and `wait_seconds`.
  - `end_run`: line 618. `end_run_with_line`: line 639.
    `end_timed_out_run`: line 685. `settle_run`: line 724.
    `settle_cancelled_run`: line 751.
- `rust/crates/lakehouse-api/src/routes/load_alerts.rs:246`
  (`close_run_record`).
- Tests that pin today's mapping with **no attempts** recorded, so their
  expectation changes under D2:
  - `rust/crates/lakehouse-api/src/routes/load_alerts.rs`, around line 2115:
    `a_failed_run_inside_the_limit_still_ends_as_a_failed_table`.
  - `rust/crates/lakehouse-api/tests/ingest_run.rs`, around line 1096:
    `a_record_left_running_after_its_run_succeeded_or_failed_is_closed_as_the_run_report_would_close_it`
    (`run-lost`).
  - `rust/crates/lakehouse-store/tests/connector_run.rs:462`:
    `the_sensor_settles_only_a_run_still_running`. It asserts the status
    only, so it stays green; leave it.

## Tasks

### T1. Store: `settle_run` picks the failure reason from the attempts

In `connector_run.rs`, in the `succeeded == false` branch of `settle_run`:

- Read the run's attempts with **one** query. Use `EXISTS` sub-selects that
  return two booleans: a final failure exists (D1); a wait with no later
  attempt exists (D2, first case).
- Pick `(EndReason, line)` per D1/D2, then call `end_run_with_line`. Keep the
  existing `Ok(_) | Err(StoreError::NotFound) => Ok(())` handling.
- Put the two new line texts in one place, next to `EndReason::phrase`, for
  example a private fn or consts, and do not repeat them in tests: test the
  stored text through `get_run_log`.
- Update the `settle_run` doc comment to say it no longer always records
  `table_failed`, and cite `SRC-73` and QA `LH-SRC-6-53`.

Acceptance: new `sqlx::test`s in
`rust/crates/lakehouse-store/tests/connector_run.rs`, with names that are
full sentences:

1. A run with a failed attempt and no wait (attempts used up) settles as
   `table_failed`, last line `run ended: failed, a table failed`.
2. A run whose last attempt announced a wait (attempt 1 failed with
   `wait_seconds = 60`, no attempt 2) settles as `other`, with the "waited
   for its next attempt" line. This is the `c7190cdd` shape.
3. A run with only succeeded attempts (some tables never started) settles as
   `other`, with the "no table failed" line. This is the alfamei shape.
4. A run with no attempts settles as `other`, with the "no table failed"
   line.
5. A run where attempt 1 failed with a wait, attempt 2 ran, and attempt 2
   failed with no wait settles as `table_failed`. A later final failure
   wins over an earlier wait.

### T2. API: tests follow D2

- `load_alerts.rs` test `a_failed_run_inside_the_limit_still_ends_as_a_failed_table`:
  - Seed one final failed attempt (`record_attempt` with an `error_class`
    and no wait) so it still pins `table_failed`.
  - Add a sibling test: a `FAILURE` with only a retry wait recorded ends as
    `other`, still counts in the streak (`degraded`, 1), and fires the same
    `connector_failure` alert as today.
- `tests/ingest_run.rs` `run-lost`: seed a final failed attempt so the
  assertion stays `table_failed`. Say why in the commit body (rule 2: the
  test changes because the mapping changed, not to get green).
- No change to `close_run_record` itself, unless the developer finds that it
  needs one. If so, stop and report.

### T3. Docs

- `CHANGELOG.md`: one line under the unreleased section.
- No feature page lists the end reasons (`git grep "a table failed" docs/core`
  is empty), so no feature-page edit.

## Verification

Do not run any cargo command on this VM (owner rule). CI verifies the Rust.
Before handoff, run only:

```bash
cd rust && cargo fmt --check   # skip if rustfmt is unavailable; say so
git status
```

Push the branch. The planner opens a draft PR, and CI's `test` job runs the
workspace. The handoff quotes the CI run, not a local "green".

## Out of scope

- Why the staging code location ended at 08:08:57 on 2026-12-17. That is an
  ops item and needs the host's `docker logs` and `docker inspect` of
  `dagster-code-location`.
- Resuming or relaunching a run the orchestrator stopped.
- A new end-reason word, a console label change, or anything in `dagster/`.

## Retest (owner, after deploy)

`LH-SRC-6-53` without stopping S3 is not possible: the bug needs a run that
dies while it waits. The retest is:

1. Stop S3 and run the connector.
2. While the log says "next attempt in …", restart `dagster-code-location`
   on the staging host. Someone with host access has to do this step.
3. Expect the last line to be "the run stopped while a table waited for its
   next attempt", and the reason to be "The run ended for another reason."

If no one can restart the code location, the S3 cycle still checks D1: let
all four attempts run (about 22 minutes), and the run must end with "a table
failed".

## Handoff

### Slice 1 (developer)

Commits on `fix/src-73-honest-run-end` (base `bb88857cf`, plan commit `35d38e4dc`):

- `a43c3c73b` SRC-73 fix(store): settle_run picks the failure reason from the attempts (T1)
- `e3e687e3e` SRC-73 test(api): the tests follow the reason picked from the attempts (T2)
- `877cc33d7` SRC-73 docs: changelog line for the honest run end (T3)

Files: `rust/crates/lakehouse-store/src/connector_run.rs`,
`rust/crates/lakehouse-store/tests/connector_run.rs`,
`rust/crates/lakehouse-api/src/routes/load_alerts.rs`,
`rust/crates/lakehouse-api/tests/ingest_run.rs`, `CHANGELOG.md`.

Commands run:

- `rustfmt --edition 2024 --check` on the four Rust files (only my hunks
  differed; two test hunks were reformatted by `rustfmt --edition 2024` on
  the store files). Clean after.
- `cd rust && cargo fmt --check`: no output (clean).
- `git status` before each commit: only the files above.

*Not verified, CI only (owner rule):* `cargo clippy`, `cargo test`, and every
new or changed `sqlx::test`. No cargo build or test was run on this machine.

Notes:

- The two new line texts are consts `STOPPED_WAITING_PHRASE` and
  `STOPPED_UNFINISHED_PHRASE` next to `EndReason::phrase`. The `table_failed`
  line is still built from `EndReason::TableFailed.phrase()`. The store tests
  assert the full stored text through `get_run_log`, as the existing
  cancelled-run test does.
- `close_run_record` code is unchanged; I only updated its doc comment to
  name the new mapping.
- `settle_run` now runs one `query_as::<(bool, bool)>` (inferred from the
  annotated tuple) before `end_run_with_line`; the query is a string
  literal, so no `AssertSqlSafe`. Not compiled: this is the call I am least
  sure of (`sqlx::query_as` with a tuple of `bool`, as at lines 356/396 of
  the same file, which use tuples of `String`).
- No plan mismatch found.

## Review

### Round 1 (planner, 2026-12-18, head before this entry `7a82fa8a4`)

No `BLOCKER`, no `SHOULD-FIX`.

- `settle_run` matches D1, D2 and D5. Both flags come from one statement,
  and the "no later attempt" check compares `(table_name, target)`.
  `target` is `NOT NULL DEFAULT ''` (migration `0175`), so the equality
  holds for reports without a target.
- `query_as` into `(bool, bool)`: `EXISTS` is never null, and sqlx
  implements `FromRow` for tuples. Checked by reading, not compiled.
- The signatures the tests use were checked against this branch:
  `failed(..)`, `AttemptReport`, `ErrorClass::Unreachable`,
  `get_run_log -> Result<Option<RunLog>>`, `RunSummary.end_reason`,
  `h.posts_to`, and `streak`.
- Accepted deviation: the store tests assert the two line texts as
  literals. That pins the words a user reads, as the `SRC-43` cancelled-run
  test already does. It is better than what the plan asked.
- `close_run_record` gets a doc-comment update only, and its code is
  unchanged, as planned.
- Verification: no cargo on this VM (owner rule). The workspace run is CI's
  `test` job on the PR.
