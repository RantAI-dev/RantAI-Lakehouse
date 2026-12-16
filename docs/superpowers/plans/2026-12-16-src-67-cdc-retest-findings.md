# SRC-67, SRC-68: change-capture findings from the 2026-12-16 retest

Base: `origin/main` at `43233bff9` (2026-12-16). Branch
`fix/src-67-cdc-retest-findings`. One pull request.

Planner and reviewer: Claude Opus. Developer: a separate non-Opus agent
(`AGENTS.md`, "Who plans, who writes, who reviews").

## Why

The retest of the `SRC-51` to `SRC-57` fixes (PR #850) on staging (build
`f59f4223b`, 2026-12-16) passed `LH-SRC-4-12` (Oracle missing setup) on every
acceptance line, with two findings:

1. **The badge flaps (`SRC-67`).** With the Oracle login's `LOGMINING` revoked
   the capture was `failed` and the badge `unhealthy` (04:25:36 UTC). A
   connection test that passed (the login could still connect) set the badge
   back to `healthy` at 04:26:12 and 04:30:18 while the capture was still
   `failed`; the orchestrator's next capture report set it `unhealthy` again
   (04:27:55). Cause: `record_test_result` writes `healthy` on any passing
   supported test and clears `capture_marked_unhealthy`
   (`rust/crates/lakehouse-store/src/connectors.rs:1697-1701`), and
   `mark_capture_unhealthy` only acts on a connector that is not already
   `unhealthy` (`rust/crates/lakehouse-store/src/capture_lag.rs:139-149`).
   Last writer wins, and the two writers disagree.
2. **A failed Oracle capture says nothing (`SRC-68`).** Twice on 2026-12-16
   a failed Oracle capture showed `failed` with no setup check, because its
   trace matched none of the fixed fragments
   (`rust/crates/lakehouse-api/src/cdc_setup_check.rs:811-913`):
   - `LOGMINING` revoked: the Kafka Connect log (staging, 2026-12-16 04:25:13
     UTC) shows `java.sql.SQLSyntaxErrorException: ORA-01031: insufficient
     privileges`, `ORA-06512: at "SYS.DBMS_LOGMNR", line 68`, raised from
     `BEGIN sys.dbms_logmnr.start_logmnr(...)` ("Got exception when starting
     mining session", `AbstractLogMinerStreamingChangeEventSource`).
   - A table the capture's dictionary could not resolve: the connector's
     trace (staging, 2026-12-16 ~04:00 UTC) said "Failed to resolve a table
     for object id 79220 in the UPDATE event with SCN 19248848 ... table was
     dropped and purged, or ... data dictionary predates a schema change".
     Restart capture (`SRC-55`) did not clear it: the capture failed again
     about 30 seconds after the restart (03:21 UTC). Deleting and recreating
     the connector (new snapshot) did.

   The feature page says it plainly today ("An error it does not know gives
   no checks"), so this is not a broken promise; it is a gap the user meets
   with no next step.

A third observation of the same morning (the console said `running` while
Kafka Connect's status said the connector was `UNASSIGNED`) is **not** a
finding: `classify_status` reads the connector state as well as the tasks and
maps `UNASSIGNED` to `starting`
(`rust/crates/lakehouse-api/src/kafka_connect.rs:150-175`, test at
`:571`), and `state()` reads Kafka Connect live (`:448-455`). The two reads
were taken at different times. Nothing to build.

## Decisions (planner)

1. **`SRC-67`: a passing test does not take back a capture's `unhealthy`.**
   In `record_test_result`, when the test is supported and passed and
   `capture_marked_unhealthy` is `TRUE`, leave `health` and
   `capture_marked_unhealthy` as they are. Every other case is unchanged: a
   passing test on a connector the capture did not mark writes `healthy`; a
   failing supported test writes `unhealthy` and clears the flag (the test now
   owns the badge, as migration `0171`'s header says); an unsupported test
   changes nothing. The capture's own report (`clear_capture_unhealthy`) is
   the only thing that puts `healthy` back after a capture failure. One SQL
   statement, no new query, no migration. Update the doc comment of
   `record_test_result` to say so. Migration `0171`'s header is not edited
   (applied migrations are never edited); its sentence "Every other writer of
   `health` (a connection test, ...) clears it" stays true for a failing test
   and is superseded for a passing one by this doc comment, which cites
   `SRC-67`.
2. **`SRC-68` part A: two more Oracle fragments.** In `cdc_setup_check.rs`,
   next to `TRACE_ARCHIVELOG` and `TRACE_SUPPLEMENTAL`:
   - `ORA-01031` **and** `DBMS_LOGMNR` in the same trace: a `missing` check,
     setting `"LogMiner privileges"` (the same setting name the connection
     test uses), message "Oracle refused to start LogMiner for this login
     (insufficient privileges). Grant LOGMINING, then Restart capture; Test
     lists every privilege the login lacks.", command
     `GRANT LOGMINING TO <login> CONTAINER=ALL;` with the login quoted by
     `oracle_ident`, or `"<login>"` written literally when the dial has no
     login. Only `LOGMINING` is named: it is the privilege `start_logmnr`
     checks, and the message sends the user to Test for the rest. Both
     fragments are required, because `ORA-01031` alone is any refused
     statement.
   - `Failed to resolve a table for object id`: a `missing` check without a
     command, setting `"Capture dictionary"`, message "The capture read a
     change to a table it cannot identify: the table was dropped and
     recreated, or changed before the capture's dictionary was taken. Restart
     capture does not clear this. Delete and recreate the connector to start
     from a new snapshot." The advice is what QA observed (Why, item 2).
   `oracle_trace_checks` gains the `user: Option<&str>` it needs for the
   command, or the new Oracle checks are added in `trace_checks` next to the
   `MySQL` ones; the developer picks whichever keeps one place per driver and
   says which in the handoff. The doc comment cites this plan and the staging
   log of 2026-12-16 the way the `SRC-52` comment cites its QA traces. The
   trace text is still never shown (principle 4).
3. **`SRC-68` part B: a failed capture always says something.** In
   `change_capture` (`rust/crates/lakehouse-api/src/routes/connector_runs.rs:533-545`),
   when the capture is `failed` and no fragment matched, or the trace could
   not be read, answer one check instead of none: setting `"Capture
   failure"`, status `unchecked`, message "Kafka Connect reports that the
   capture failed with an error this version does not explain. Run Test to
   check the source's setup, then Restart capture. The error is in the Kafka
   Connect log of connector lakehouse-<id>." with the real connector name,
   which is the API's own name, not upstream text. No command. `unchecked`, not
   `missing`: no setting is known to be missing. Every driver gets it, not
   only Oracle. The fallback lives in `cdc_setup_check.rs` as a pure function
   (for example `unexplained_failure(connect_name: &str) -> SetupCheck`) so it
   is unit-tested there, and the route calls it.
4. **The console needs no change.** `connector-change-capture-panel.tsx:95-96`
   already renders any `setupChecks` the answer carries, with the status word
   and the command. The developer confirms that an `unchecked` check with no
   command renders without an empty command box. If it does not, the
   developer stops and reports instead of changing the UI.
5. **Docs.** Update `docs/core/features/databases-and-change-capture.md`: the
   "Failed captures" section (`:210-222`) and the Oracle all-column paragraph
   (`:298-303`). The section has to say that a failed capture always shows a
   reason or the "Capture failure" check, list the Oracle fragments, and say
   that a passing test does not clear a capture's `unhealthy`. Add rows
   `SRC-67` and `SRC-68` to `docs/core/BACKLOG.md` (Task, Data, P2, In
   Progress, source QA `LH-SRC-4-12`), placed after `SRC-57`, plus their rows
   in the Started/Shipped table (Started 2026-12-16).

## Tasks (one commit each, in this order)

1. **`SRC-67` store.** `record_test_result` per decision 1, with its doc
   comment. Tests in `rust/crates/lakehouse-store/tests/connectors.rs`:
   - a connector with `health = 'unhealthy'` and
     `capture_marked_unhealthy = TRUE` stays `unhealthy` with the flag still
     `TRUE` after a passing supported test; `last_test_at` is stamped and the
     probe history row is written;
   - with the flag set, a failing supported test leaves `unhealthy` and
     clears the flag;
   - without the flag, a passing test still writes `healthy`, as before.
   Acceptance: the tests exist, and their names are full sentences.
2. **`SRC-67` API.** Extend
   `the_connectors_health_follows_its_capture`
   (`rust/crates/lakehouse-api/src/routes/capture_lag.rs:924-978`): after a
   `FAILED` report, `record_test_result(..., true, true, ...)` leaves the
   badge `unhealthy`; a `RUNNING` report then puts `healthy` back. Keep the
   existing assertions. Cite `SRC-67` at the new lines.
3. **`SRC-68` setup checks.** Decisions 2 and 3 in `cdc_setup_check.rs`,
   with unit tests:
   - a trace holding the 2026-12-16 lines (`ORA-01031` with
     `SYS.DBMS_LOGMNR`) gives exactly the `LogMiner privileges` check with
     the `GRANT LOGMINING TO "C##QACDC" CONTAINER=ALL;` command for login
     `c##qacdc`;
   - `ORA-01031` without `DBMS_LOGMNR` gives no check;
   - the object-id trace gives the `Capture dictionary` check;
   - `unexplained_failure` names the connector and has no command.
   Use a made-up login and object id in the tests, not the QA values
   (rule 12).
4. **`SRC-68` route.** `change_capture` answers the fallback when a failed
   capture explains nothing, per decision 3. Test in the `#[cfg(test)]`
   module of `connector_runs.rs`, next to
   `restarting_a_capture_restarts_only_what_failed_and_says_why_it_cannot`
   (`:1644`), which already mocks Kafka Connect with wiremock: a
   Kafka Connect saying `FAILED` with an unknown trace gives one `unchecked`
   check named `Capture failure`; a `RUNNING` connector gives no checks; a
   known trace still gives only its known checks, with no fallback added.
5. **Docs.** Decision 5. Append the developer handoff to this file.

## Verification (developer)

Builds and tests run in GitHub CI only, never on this VM (product owner,
2026-12-14). Do not run `cargo build`, `cargo check`, `cargo clippy` or
`cargo test` here. Per commit, run `cd rust && cargo fmt --check`. If you
touch TypeScript, run `bun run typecheck` and `bun run lint`. The handoff
lists the commits and the commands you ran with their output. Everything
CI will verify is marked *not verified*, with the reason "builds and tests
run in CI".

## Out of scope

- The `UNASSIGNED` observation (Why, last paragraph): no change.
- Matching other `ORA-` errors, or changing what Restart capture does for a
  dictionary failure (for example forcing a new snapshot). If the review
  thinks a recovery action is needed, that becomes its own backlog row.
- `SRC-59` and `SEC-107` (PR #852): separate work.
- Any UI change (decision 4).

## Handoff

### Handoff (developer, 2026-12-16)

Commits on `fix/src-67-cdc-retest-findings`, one per task:

1. `04d0d4dfa` SRC-67 fix(store): `record_test_result` keeps `health` and `capture_marked_unhealthy`
   on a passing supported test when the flag is set (one statement, no migration); three tests in
   `lakehouse-store/tests/connectors.rs`.
2. `50e855184` SRC-67 fix(api): `the_connectors_health_follows_its_capture` extended (passing test
   leaves `unhealthy`, a `RUNNING` report puts `healthy` back).
3. `c331363f9` SRC-68 fix(api): `LogMiner privileges` and `Capture dictionary` fragments,
   `unexplained_failure`, unit tests.
4. `abbf1cd6b` SRC-68 fix(api): `change_capture` answers the fallback; route test
   `a_failed_capture_always_shows_a_reason_or_the_capture_failure_check`.
5. this commit: docs (feature page, `BACKLOG.md` rows and Started rows) and this handoff.

Decision 2, where the Oracle checks live: in `oracle_trace_checks`, which gained the
`user: Option<&str>` parameter (its only caller is `trace_checks`, which passes its own `user`), so
Oracle stays in one place. Existing tests of `oracle_trace_checks` pass `None`.

Decision 4: `connector-setup-checks.tsx` renders the command box only when `check.command` is set
(`:42`), so an `unchecked` check with no command needs no UI change. TypeScript was not touched.

Commands run (all in `/home/hv/lakehouse-cdc-fixes2/rust`):

- `cargo fmt --check` after each task: clean (no output) on commits 1 to 4, after running `cargo fmt`
  once on the lines I wrote where it asked for a change.

Not verified, reason "builds and tests run in CI" (product owner, 2026-12-14): `cargo clippy`,
`cargo test` for `lakehouse-store` and `lakehouse-api`, the new and changed tests, `bun` checks (not
needed, no TypeScript touched), the compose and Python lines (not touched).

Doubts about compiling: the new route test builds its status mock with a closure that borrows
`server` and a cloned path (modelled on `kafka_connect_says` in `capture_lag.rs`); the store tests
read the flag with `sqlx::query_scalar` and infer `bool` from the function's return type; the seeded
connector `conn-pg-lakehouse` is used for the store tests (as existing tests do) and the history
assertion only checks the newest row, not the count.

Fix round 1: BLOCKER 1 fixed; the two original assertions (`history.len() == 1`, `history[0].ok`) are back in `supported_probe_writes_exactly_one_history_row`. My task-1 edit had hit that test by mistake (a replace that matched two places). `cargo fmt --check` clean; nothing else run.

## Review

### Round 1 (planner, 2026-12-16, head `515e9d37d`)

Read the whole diff against the plan and `AGENTS.md`; anchors re-checked. No
cargo run here (CI only); `cargo fmt --check` is the developer's.

- **BLOCKER 1 (rule 2).** `supported_probe_writes_exactly_one_history_row`
  (`rust/crates/lakehouse-store/tests/connectors.rs`) lost
  `assert_eq!(history.len(), 1)`; it was replaced by a "newest row is ok"
  assertion. The plan did not ask for it, the test's name and doc promise
  exactly one row, and `SRC-67` does not change how many history rows a test
  writes. Put the original two lines back (`assert_eq!(history.len(), 1);`
  `assert!(history[0].ok);`) and cite this finding in the commit body.
- Decision 1: the SQL matches (old row values in `SET`, flag kept on a
  passing test, cleared on a failing one). Store and API tests cover the
  three cases. OK.
- Decisions 2 and 3: fragments, messages, commands and the fallback match
  the plan; the trace text never reaches the answer, and the route test
  asserts it (`secret-detail`). `connect_connector_name` is reused, with a
  fallback that cannot be reached for an id the route already found. OK.
- Decision 4: `connector-setup-checks.tsx:42` renders the command only when
  set. OK, no UI change.
- Docs and backlog rows: OK.

### Round 1 closed (planner, head `f44a131a2`)

BLOCKER 1 fixed in `f44a131a2`: the test file now only gains lines against
the base (`git diff 43233bff9..HEAD --numstat`: 86 added, 0 removed).
`cargo fmt --check` re-run by the planner: clean. No open finding. Clippy and
tests: *not verified* here, they run in CI on the pull request.
