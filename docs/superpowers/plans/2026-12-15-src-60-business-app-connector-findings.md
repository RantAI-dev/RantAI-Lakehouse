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

(developer)

## Review

(planner)
