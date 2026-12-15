# SRC-60 to SRC-65: business-app connector findings from QA

Base: `origin/main` at `3de203570` (2026-12-15). Branch
`fix/src-60-business-app-connectors`. One pull request.

Planner and reviewer: Claude Opus. Developer: a separate non-Opus agent
(`AGENTS.md`, "Who plans, who writes, who reviews").

## Why

The `SRC-3` acceptance tests on staging (2026-12-03 to 2026-12-11; Salesforce
Developer Edition, HubSpot free, ServiceNow developer instance) passed with
six findings. Each one makes a case "Pass with findings" or "Fail" in the QA
base. They are fixed here so the cases can be retested to Pass.

| Item | QA finding | What happened |
| --- | --- | --- |
| `SRC-60` | `SF-F2` (`LH-SRC-3-03`) | A Salesforce run of two or more tables fails one table with "The source refused the sign-in"; one table per run always works |
| `SRC-61` | `SF-F3` (`LH-SRC-3-04`, `-06`; Salesforce, HubSpot, ServiceNow) | "Add only new rows, one per key" fails on every run once the data has a column the Bronze table lacks, as "A setting was rejected"; only a manual Replace recovers |
| `SRC-62` | `SN-F1` | A wrong client secret makes the sign-in say "the connector needs to sign in again", which cannot help; the provider's error code is not logged |
| `SRC-63` | `SN-F2`, and the "Signed in" + "The provider refused the last run" pair | After Sign in again succeeds the panel keeps "Waiting for the provider..." for ten minutes; the refused mark stays until a new run |
| `SRC-64` | `SN-F3`, `SN-N5` | "Add by name" saves any text as a ServiceNow table (`incident; drop`, a path with `../`); the run then fails and the connector turns Degraded |
| `SRC-65` | `SN-F4`, and the stale "already running" message | A hand-typed incremental cursor that is not a column is saved; the run fails. The red "a run for this connector is already running" stays after the run ends |

## Decisions (planner, 2026-12-15; the owner may overrule before merge)

1. **`SRC-60`: the tables of an authorization-code OAuth connector are read
   one at a time, and a refused refresh re-reads the stored token once.**
   Today each table is a mapped Dagster step (`ingest_factory.py:1809-1824`),
   each step reads the same refresh token (`_resolve_object_secrets`,
   `ingest_factory.py:469-513`) and refreshes it on its first request
   (`adapters/rest.py:297-320`); with rotation the second refresh uses a
   revoked token. Passing one access token to all steps would put a resolved
   secret into step payloads, which `ingest_factory.py:1739-1741` forbids, so
   that option is rejected. The run of an `oauth2_authorization_code`
   connector runs its mapped steps with a concurrency of one (multiprocess
   executor `max_concurrent: 1` in that run's config, or a tag limit; the
   developer picks the one Dagster accepts for a single run and says which).
   As a second guard, a refresh refused with 400/401 re-reads the stored
   refresh token once and retries if it changed; if it did not change, the
   refusal stands. Other connectors keep their parallel steps.
2. **`SRC-61`: before a merge into an existing Bronze table, the table gains
   the columns the incoming data has and it lacks.** The merge path is
   `sink.py:1216-1218` (`merge` / `upsert`); nothing on that path evolves the
   schema (only the replace path does, `_retype_in`, `sink.py:847`). Add the
   missing columns, nullable, with `update_schema().union_by_name` or
   `add_column` through `history.open_table` (`sink.py:1181`), then merge.
   Only additions: a changed type or a dropped column keeps today's
   behaviour. A column left out by the person (`SRC-48`) is never added. A
   column held by an "Ask first" schema policy is not added before it is
   approved (`schema_observer.py`). If dlt gives no point between normalize
   and load to do this, the developer stops and reports with what it found,
   before choosing a catch-evolve-retry.
   Also: a pyiceberg field-name mismatch is no longer classed
   `setting_rejected` (`ingest_errors.py:546-554`); it gets the class the
   classifier already has for a table that does not match its data, or, if
   none fits, the developer reports which classes exist before adding one.
3. **`SRC-62`: the token endpoint's `error` code is read into a closed set and
   chooses the message.** In `token_request` (`connector_oauth.rs`), on
   400/401/403 read at most 2 KiB of the body, parse the RFC 6749 `error`
   field and map it to `invalid_client`, `invalid_scope`, `invalid_grant`,
   `unauthorized_client` or `other`. Never put the body's text in a response
   or a log; log the enum. Code exchange with `invalid_client`,
   `unauthorized_client` or `invalid_scope`: "The provider refused this app's
   credentials. Check the client ID, the client secret and the scopes, then
   sign in again." `invalid_grant` and `other` keep today's text. The probe
   (`connector_probe.rs:1062-1066`) uses the same split. The allowlisted
   `error` query value of a declined callback is logged too.
4. **`SRC-63`: the panel waits for a new sign-in, not for a first one.** Add
   `signedInAt` (time of the last stored refresh token, from the row
   `store_refresh_token` writes) to the OAuth status response
   (`routes/connector_oauth.rs:195`, `contracts/connectors.ts:316`). The
   panel (`connector-oauth-panel.tsx:118-125`) stops waiting when
   `signedInAt` is newer than when the person pressed Sign in. A
   "Stop waiting" button sits next to Check again, because a provider such as
   ServiceNow does not come back after Deny. The refused mark
   (`useSignInRefused`, `:47-64`) shows only when that run ended after
   `signedInAt`. The `lakehouse-oauth` `postMessage` of the callback page has
   no listener and the window opens with `noopener`: remove the dead post and
   say why in a comment.
5. **`SRC-64`: a ServiceNow table name is checked for shape at save, in the
   form and in the API.** The rule is the one the loader applies,
   `^[a-z][a-z0-9_]{0,79}$` (`saas/vendors/servicenow.py`, `_TABLE_NAME`).
   The API refuses a bad name with 422 and a fixed message naming the rule
   (`validate_saas_dial_post_parse`, `ingest_spec.rs:1598+`); the form says
   the same before save (`connector-ingest-panel.tsx:616-623`). Whether the
   table exists is not checked at save (it needs a discovery run); out of
   scope.
6. **`SRC-65`: the cursor of a business-app table is the one the connector
   reads by.** First the developer confirms whether a SaaS vendor's own
   cursor (`servicenow.py`, `CURSOR_FIELD`) or the spec's `incrementalKey`
   decides the read. If the vendor's wins: the form shows it read-only for
   that vendor. If the spec's wins: the form offers only known columns and,
   when none are known yet, reads them before save as the SQL path does
   (`readsColumnsAhead`), and the API refuses a cursor that is not among the
   observed columns when it has them. The developer reports which case it
   is before building. The "already running" error of Run now is cleared when
   the watched run ends (`connector-ingest-panel.tsx:1621`).

### Planner answers to the handoff (2026-12-15)

1. SRC-61: ACCEPTED, the empty snapshot before the merge, only when the merge's incoming columns include one the current snapshot's schema lacks (no extra snapshot otherwise). Comment at the site: the pyiceberg 0.12.0 upsert behaviour with file:line in the installed package, and that dlt already unions the schema (pyiceberg.py:101-103). Tests in test_sink_dedup_modes.py (loader marker): (a) a second incremental run whose rows carry a new column succeeds and the column holds the values — show in the handoff that this test FAILS without the fix; (b) a table already stuck from an earlier failed run (schema evolved, no snapshot) loads on the next run; (c) no extra snapshot when no column was added; (d) a left-out column (SRC-48) and a column held by Ask first are still not added. Classifier unchanged; say so in the commit body.
2. SRC-63: ACCEPTED, new nullable column connector.oauth_signed_in_at, written only by the sign-in callback after the refresh token is stored. Migration number 0173 (main ends at 0170 and open PR #850 adds 0171 and 0172), file name rust/migrations/0173_connector_oauth_signed_in_at.sql with a why-header; it is never set by the rotation route. Then build the rest of decision 4: signedInAt in the status response and contract, the panel stops waiting when signedInAt is newer than the moment Sign in was pressed, and the refused mark shows only when that run ended after signedInAt. Tests: Rust unit/API test for the field (store + route), TS tests in connector-oauth-panel.test.tsx for "already signed in, token replaced" and for the refused mark hidden after a newer sign-in.
3. SRC-64: CONFIRMED, your own function on the save path. The status must be 422 as decided (fixed message naming the rule); if the existing save path makes 422 awkward, say why in the handoff rather than changing it.
4. SRC-65: NOT in this PR. Add a backlog row SRC-66 (Data, P3, Todo): for HubSpot, Zendesk and Google Analytics the cursor is chosen per object and the console is not told which, so a wrong cursor still fails at run time; Source: QA SN-F4 follow-up, plan 2026-12-15-src-60. Mention it in the feature page's limits.

## Tasks, in order (one commit each)

Python first, then Rust, then TypeScript, so the Rust work sits together.

1. `SRC-61` sink: evolve before merge; a test in `test_sink_dedup_modes.py`
   (marker `loader`): a second incremental run whose rows carry a new column
   succeeds and the column holds the values; a left-out column and a held
   column are not added. Classifier change with a test in
   `test_ingest_errors.py`.
2. `SRC-60` loader: serial steps for authorization-code OAuth runs; re-read
   on refused refresh. Tests in `test_adapters_rest_oauth.py` (two sessions
   from one secret, the provider revokes the old token after one use: the
   second session succeeds after the re-read; unchanged token: the refusal
   stands) and `test_ingest_factory.py` (the run config of such a connector
   is serial, another connector's is not).
3. `SRC-62` Rust: the closed `error` set, messages, logging. Unit tests next
   to the existing `TokenFailure::Refused` test and a case in
   `tests/connector_oauth_flow.rs`. No body text in any response
   (`tests/sec11_guard.rs` stays green, no new allowlist entry).
4. `SRC-63` Rust part: `signedInAt` in the status response, with its test;
   `POLICY_TABLE` unchanged (same route).
5. `SRC-64` Rust part: the shape check, 422, unit tests in `ingest_spec.rs`
   and one API test.
6. `SRC-65` investigation result written into the handoff; then its Rust part
   if the spec's cursor wins.
7. TypeScript: `SRC-63` panel, `SRC-64` form check, `SRC-65` cursor and the
   "already running" reset, with tests in `connector-oauth-panel.test.tsx`
   and `connector-ingest-panel.test.tsx`.
8. Docs: the feature page of the business-app connectors gets the new
   behaviours and limits; `BACKLOG.md` rows `SRC-60` to `SRC-65` (status In
   Progress, Source the QA IDs) and their Dates rows.

## Checks

- On the development machine only: `cargo fmt --check`, `bun run typecheck`,
  `bun run lint`, the touched TS test files, `cd dagster && python -m pytest`
  on the touched test files, and the two `ops/lint` scripts. **No cargo
  check, clippy, test or build on this machine** (owner's rule, 2026-12-14):
  the developer pushes nothing; the planner pushes and GitHub CI runs the
  Rust work. The handoff says *not verified* for anything not run.
- Loader tests with the `loader` marker need the CI image if they do not run
  locally; say so.

## Out of scope

- Checking that a typed ServiceNow table exists at save (needs discovery).
- The other `SRC-3` observations: HubSpot IDs stored as `double`, the
  inclusive cursor re-reading the last row (no duplicate results), the
  three-commit merge being visible between commits, ClickHouse not seeing a
  Bronze table Trino sees.

## Handoff

Developer, 2026-12-15. Nothing is pushed. **`SRC-61` is not fixed, and
`SRC-63` is only partly built**: both stopped where the plan does not match
the code. Four questions for the planner are below.

### State per item

| Item | State |
| --- | --- |
| `SRC-60` | Built |
| `SRC-61` | **Stopped**, no code (question 1) |
| `SRC-62` | Built |
| `SRC-63` | Partly: dead `postMessage` removed, "Stop waiting" added. `signedInAt`, the wait and the refused mark **not built** (question 2) |
| `SRC-64` | Built; the API check is not where the plan's anchor puts it (question 3) |
| `SRC-65` | Built for the six vendors with one cursor column; no Rust part (question 4) |

### Commits

- `a36ec5ce8` SRC-60 fix(ingest): read a browser sign-in's tables one at a time
- `fd1234694` SRC-62 fix(api): say when the provider refused the app's own credentials
- `cf4e83523` SRC-63 fix(api): drop the sign-in page's message to a window that is not there
- `b4b0b5a6c` SRC-64 fix(api): refuse a ServiceNow table name of the wrong shape at save
- `ef89f26b5` SRC-63, SRC-64, SRC-65 fix(console): stop waiting, check table names, fix the cursor
- `849fb95ab` SRC-60 to SRC-65 docs: backlog rows and limits
- this entry

### `SRC-60`: the serial run

Mechanism: the multiprocess executor's `max_concurrent: 1`, in that run's own
config (`execution.config.multiprocess.max_concurrent`). Not a tag limit:
run-level tag limits count runs, not the steps of one run. It works for a
single run because it is executor config of that run; other runs keep their
parallel steps. Checked with a throwaway job of three 3-second mapped steps:
steps overlapped by default and did not with the setting.

Both launchers set it: the schedule sensor (`ingest_factory.py`) and the
API's Run now (`routes/connectors.rs`, `ingest_run_config`). Task 2 names
only the loader, but Run now sends its own run config and is what QA used.
A launch by hand from Dagster's console does not get it (there only the
one-time re-read protects). Such runs take longer; `max_runtime` still
applies.

### Commands run

| Command | Result |
| --- | --- |
| `cd dagster && python -m pytest dispar_orchestrate -q -p no:cacheprovider -W ignore` (local venv: dlt 1.30.0, pyiceberg 0.12.0, dagster 1.13.20; `loader` tests included) | 2976 passed, 1 skipped, on `849fb95ab` |
| `bun run test` (`bun test src`), after `bun install --frozen-lockfile` | 5784 pass, 1 skip, 0 fail (before `ef89f26b5` was committed; later commits change docs only) |
| `bun run typecheck` | clean |
| `bun run lint` | 0 errors, 14 warnings |
| `cd rust && cargo fmt --check` | clean |
| `python3 ops/lint/check_intra_package_imports.py` | OK |
| `python3 ops/lint/check_bare_iceberg_count.py` | OK |

### Not verified

- **No Rust was compiled, linted or tested** (owner's rule). New and changed
  Rust tests have never run. CI is the verdict, also for `clippy` and
  `tests/sec11_guard.rs`.
- `docker compose` checks: not run (compose is not touched).
- Nothing was tried against Salesforce, HubSpot, ServiceNow or staging.
- A browser check of the console changes: not done.

### Question 1, `SRC-61`: the plan's step changes nothing

dlt 1.30.0 already adds new columns before a merge
(`dlt/common/libs/pyiceberg.py:103` in `merge_iceberg_table`, `:445` in
`evolve_table`). The failure is in pyiceberg 0.12.0: `Transaction.upsert`
scans the matched rows through `use_ref` (`pyiceberg/table/__init__.py:939`),
which projects the schema of the **current snapshot**. A schema change makes
no snapshot, so those rows lack the new column, and
`upsert_util.py:92` (`source_table.cast(target_table.schema)`) raises
`ValueError: Target schema's field names are not matching ...`. It reaches
`ingest_errors.py:546` as `setting_rejected`. Product side of the merge:
`adapters/sink.py:1217-1218`.

Measured with throwaway tests (removed) on the local Lab harness, a second
`incremental_dedup` run:

| Second run | Today | With the candidate fix |
| --- | --- | --- |
| New column | fails | succeeds, values stored |
| Changed type (dlt adds `n__v_text`) | fails | succeeds |
| Dropped column | succeeds; the updated row's value becomes null | unchanged |
| Table already stuck from an earlier failure | fails | repaired |

Candidate fix, **not committed**: wrap dlt's `merge_iceberg_table` (the way
`adapters/iceberg_stream.install` already patches the Iceberg job) and, when
the current snapshot's schema lacks a column of `table.schema()`, first
commit one empty snapshot
(`iceberg_snapshot.write_one_snapshot(table, tx, iter(()), replace=False)`).
It leaves one extra snapshot, with the same rows, in the table's history on a
schema change. Left-out and held columns never reach the data, so they are
not added. **Decide:** accept this, or choose another.

Error class (also a stop-and-report): the classes are `unreachable`,
`timeout`, `source_busy`, `api_unreachable`, `sign_in_refused`,
`address_refused`, `unsupported`, `setting_rejected`,
`schema_decision_pending`, `other`, `permission_missing`, `rate_limited`,
`not_signed_in`. None means "the table does not match its data". The
classifier is unchanged. With the fix this `ValueError` no longer occurs.
**Decide:** leave it, use `other`, or add a class.

### Question 2, `SRC-63`: no row holds the time of the stored token

`store_refresh_token` (`routes/connectors.rs:2272`) goes through
`replace_credentials` (`:2236`), which swaps only refs that changed
(`:2243`). The managed ref of the token is fixed, so a second sign-in writes
the sealed file and **no database row**. The first sign-in does update
`connector.secret_ref_secondary`, but `connector` has no column for when.
So `signedInAt` cannot come "from the row `store_refresh_token` writes".

Recommended: a migration (`0171`) adding
`connector.oauth_signed_in_at timestamptz`, set **by the sign-in callback
only**. Rotation reports from runs also call `store_refresh_token`; a time
that moves on a rotation would end the wait and clear the refused mark
without any new sign-in. The other way, the sealed file's modification time,
needs no migration but moves on rotations too. **Decide.**

### Question 3, `SRC-64`: where the API checks

The plan's anchor, `validate_saas_dial_post_parse` (`ingest_spec.rs:1598`),
sees only `dial.objects`. "Add by name" saves into `sourceObjects`. A refusal
there is also a 400 (`dial_refusal`, `routes/connectors.rs:616`), not the
decided 422. The check is therefore its own function
(`servicenow_table_names_are_valid`), called by the save, reading both lists.
The console and the assistant's `set_ingest_spec` share that save. **Confirm.**

### Question 4, `SRC-65`: which cursor wins, and what is left

The vendor's wins: `adapters/saas.py:308` refuses an incremental load whose
`incrementalKey` differs from the declaration's cursor. So there is no Rust
part and the form shows the column read-only.

The console is not told a vendor's cursor. For the six vendors with one
`CURSOR_FIELD` the form holds a copy, checked against the Python by
`saas-tables.test.ts`. HubSpot, Zendesk and GA4 name it per object and keep
the editable field, so a wrong column there still fails at the run. Closing
that means sending `cursor` with each listed object (`discover.py`, then the
console). **Decide:** in this pull request or a new item.

### Second handoff (2026-12-15, after the planner's answers)

Developer. Nothing is pushed. `SRC-61` and the rest of `SRC-63` are built;
`SRC-66` is a backlog row.

#### Commits

- `793d98fb9` SRC-60 docs(plan): the planner's answers to the handoff
- `6bf8d50bf` SRC-61 fix(ingest): merge rows that bring a new column
- `94c81a120` SRC-63 fix(oauth): wait for a new sign-in, not for a first one
- `d73532bca` SRC-66 docs: the per-object cursor follow-up, and what SRC-61 and SRC-63 do now
- this entry

#### `SRC-61`

`adapters/iceberg_stream.py`, `_snapshot_new_columns`, in front of dlt's
`merge_iceberg_table`. The empty snapshot carries the load's author, as the
load's other writes do. The classifier is unchanged.

The new tests with the call to the fix taken out
(`python -m pytest dispar_orchestrate/test_sink_dedup_modes.py -k
"new_column or stuck or extra_snapshot or left_out_nor"`): **3 failed, 1
passed**. Failed with `ValueError: Target schema's field names are not
matching the table's field names`:
`test_incremental_dedup_merges_rows_that_bring_a_new_column`,
`test_a_table_left_stuck_by_an_earlier_failed_merge_loads_on_the_next_run`,
`test_a_merge_adds_neither_a_left_out_nor_a_held_column`. Passed, as it
should either way: `test_a_merge_that_brings_no_new_column_writes_no_extra_snapshot`.
With the fix the file has 42 passed.

The left-out and held columns are tested through `keep_only`, which is what
the factory hands the load for both; the test does not go through the API's
schema decision.

#### `SRC-63`: two choices for the reviewer

- "Newer than the moment Sign in was pressed" is judged as "different from
  the `signedInAt` the panel had when Sign in was pressed". Both times are
  then the server's; a browser clock a few minutes ahead would otherwise keep
  the panel waiting.
- When the time cannot be written after the token is stored, the sign-in
  still succeeds and a warning is logged. Sign-out does not clear the column.

#### `SRC-64`

The save path answers 422 as decided; nothing was awkward. No change.

#### Commands run, on `d73532bca`

| Command | Result |
| --- | --- |
| `cd dagster && python -m pytest dispar_orchestrate -q -p no:cacheprovider -W ignore` | 2980 passed, 1 skipped |
| `bun run test` | 5786 pass, 1 skip, 0 fail |
| `bun run typecheck` | clean |
| `bun run lint` | 0 errors, 14 warnings |
| `cd rust && cargo fmt --check` | clean |
| `python3 ops/lint/check_intra_package_imports.py` | OK |
| `python3 ops/lint/check_bare_iceberg_count.py` | OK |

#### Not verified

- **No Rust was compiled, linted or tested**, and migration `0173` was never
  applied to a database. CI is the verdict.
- `docker compose` checks: not run (compose is not touched).
- Nothing was tried against a real vendor, staging, Lakekeeper or in a
  browser. The `SRC-61` tests use a local Iceberg catalog.
- Migration `0173` assumes PR #850 (`0171`, `0172`) as described; that PR was
  not read.

#### Seen, not changed

While it waits, the sign-in panel replaces itself with a loading skeleton at
every poll (2 seconds): `useService` gets `reloadKey` among its `deps`, so
`keepDataOnReload` does not apply. It was so before, and "Stop waiting" now
sits in that panel. **Decide** whether to fix it here (call `reload()`
instead).

### Third handoff (2026-12-15, after review round 1)

Commit `147a2a3cc` SRC-63 fix(console): the sign-in panel does not flash while it
waits. Both hooks of the panel are asked again with `reload()`. The new test
keeps the status unanswered during a poll and expects the same "Stop waiting"
button on screen; it fails against the panel as it was.

| Command, on `147a2a3cc` | Result |
| --- | --- |
| `bun run typecheck` | clean |
| `bun run lint` | 0 errors, 14 warnings, none in the panel |
| `bun test src/features/connectors/connector-oauth-panel.test.tsx` | 15 pass, 0 fail |

Not run: the rest of the TypeScript suite (the detail page's tests also draw
this panel), and no browser check. Nothing is pushed.

## Review

Round 1 (planner, 2026-12-15), on the whole diff, by reading: nothing was
compiled on the development machine (owner's rule: Rust builds run in CI).
The verdict on the Rust code is the CI run of the pull request.

**No open BLOCKER.** Accepted as built:

- `SRC-60`: `max_concurrent: 1` on the run's multiprocess executor, set by both
  the API ("Run now", `ingest_run_config`) and the schedule
  (`_ingest_run_config`, checked with `validate_run_config`). A run launched by
  hand from Dagster's console is not serial; written on the feature page. The
  re-read after a refused refresh goes through the allowlisted resolver.
- `SRC-61`: the plan's premise was wrong (dlt already unions the schema); the
  developer stopped and reported, and the empty snapshot was decided in the
  planner's answers. Three of the new tests fail without the fix.
- `SRC-62`: only a closed `RefusalCode` is read from a refusal and logged;
  the body is capped at 2 KiB and never reaches a response or a log.
- `SRC-63`: migration `0173` is additive and nullable, written only by the
  callback; the dead `postMessage` is gone; the panel compares `signedInAt`
  with the value held when Sign in was pressed (no browser clock involved).
- `SRC-64`: 422 with a fixed rule text, not echoing the name.
- `SRC-65`: one-cursor vendors only; the per-object vendors are `SRC-66`.

`origin/main` with #850 merged in without conflicts; `0173` follows `0172`.

To check on staging before the QA retest, because no gate covers it: a
Salesforce run of two tables with rotation on; an incremental HubSpot load
after a new property gets values; a ServiceNow sign-in with a wrong secret,
then Sign in again with the right one.
