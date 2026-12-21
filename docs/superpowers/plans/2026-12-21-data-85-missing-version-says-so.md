# DATA-85: a query pinned to a version that is gone says so

Backlog: `DATA-85` (P3, Task). QA case: `LH-DATA-58-05`. Base:
`origin/main` at `c06b9f8e9`. Branch:
`fix/data-85-missing-version-says-so`. One PR.

## What QA saw (staging, 2026-12-21)

A raw table was queried at version `1234567890123456789`, which it does not
have, on both engines. The same was tried with another table's version id,
with `0`, and with an id too large for 64 bits. Every run answered:

```
422 {"error": "The engine could not run this statement. Reference: …"}
```

Nothing leaked and no run fell back to the current rows. But that sentence is
the default for every cause we do not name, and the console adds "Check the
input before sending it again." Versions expire (7 days by default), so a
saved query with an old pin ends up here and the person is not told why.

## Cause (planner, read at `c06b9f8e9`)

- `ClickHouse`: `clickhouse_statement_sentence`
  (`rust/crates/lakehouse-api/src/upstream_error.rs`) names causes by error
  code. The code of this failure is not one of them.
- `Trino`: `lakehouse-trino` drops the error name, so
  `query_failure_for_console` always gives the default sentence. Its doc says
  that reading the message for a cause would be guessing (principle 2).

## Decisions (made; not the developer's to change)

- **D1. Ask the catalog, do not read the engine's text.** When the engine
  refuses a pinned statement, the API loads the pinned table from the Iceberg
  catalog and looks for the version id. Found missing is a fact, and it is
  the same check for both engines.
- **D2. The sentence** is a constant beside `STATEMENT_FAILED_SENTENCE`:
  `This version of the table does not exist or has expired. Choose another version.`
  It is followed by ` Reference: <id>` as today, with the same reference the
  log line has. The raw text is still logged exactly once. No version id and
  no table name in the message.
- **D3. The status stays 422**, like every other statement the engine
  refuses.
- **D4. When the check runs.** Only when all of these hold: the engine
  refused the statement (not a time limit, a Stop, an outage or a row cap);
  the sentence would be the default one; the statement has a pin. A cause we
  already name (unknown column, syntax, …) keeps its sentence. A successful
  run pays nothing.
- **D5. What is checked.** The pins are read from the parsed statement, with
  the dialect the engine uses, never by searching the text:
  - `ClickHouse`: every `iceberg_snapshot_id` in a `SETTINGS` clause,
    subqueries included. It applies to every raw table the statement reads,
    so it is missing when any of them does not have it.
  - `Trino`: each `FOR VERSION AS OF <id>` against its own table only.
  - An id of digits that does not fit `i64` is missing: no version can have
    it. An id that is not a plain number is no pin here, so the message is
    the one of today.
  - Only raw tables (`bronze.<name>`, see `raw_table_name`) are looked up,
    by their canonical names. The gate has already let the caller read them.
- **D6. Unsure means the default sentence.** A catalog that is down, slow
  (one limit of 5 s for the whole check), or without the table changes
  nothing: the person gets today's message, never a guess and never a
  different error. The failed check is logged as a warning with no engine
  text.
- **D7. Both copies.** The console's response and the History row say the new
  sentence. For the assistant (`FailureText::Assistant`) the model's copy
  keeps the engine's trimmed diagnosis (the SEC-11 exception, unchanged) and
  only the recorded copy changes.
- **D8. Stop wins.** A run stopped by the person stays "stopped" and does not
  wait for the check.
- **D9. No migration, no console change, no new route.**

## Anchors (verified at `c06b9f8e9`)

- `rust/crates/lakehouse-api/src/upstream_error.rs`: `StatementFailure`,
  `STATEMENT_FAILED_SENTENCE` ~566, `clickhouse_statement_sentence`,
  `ch_failure_for_console`, `query_failure_for_console`, `statement_failure`,
  `console_statement_failure`. `StatementFailure` must carry what D4 needs
  (whether the cause is unnamed, and the reference); do not find it by
  comparing strings.
- `rust/crates/lakehouse-api/src/routes/query.rs`: `raw_table_name` ~1060,
  `referenced_table_names` ~1479, `ALLOWED_SETTING` ~1553, `SettingsFinder`
  ~1562 (an existing visitor over `SETTINGS`), `EngineFailure` ~1662,
  `execute_query_against_engine` ~1786, `DetachedRun` ~1882,
  `run_engine_and_record` ~1933 (it has the state, the statement the engine
  ran, the engine and the stop flag, and it writes the History row, so the
  check belongs before that write), `map_trino_error` ~2862.
- `rust/crates/lakehouse-api/src/lakehouse_catalog.rs`: `call`.
- `rust/crates/lakehouse-iceberg/src/rest.rs`: `load_table_detail` ~559 and
  `TableDetail::snapshots`. It reads metadata only, no manifests.
- `rust/crates/lakehouse-api/src/sql_rewrite.rs`: how a `Trino` table version
  is parsed (`DATA-21`).
- Tests: `rust/crates/lakehouse-api/tests/query_author_exception.rs`
  (planted engine errors) and `tests/bronze_inventory.rs` (a mocked
  catalog). `ops/g8/g8_time_travel_test.py` (both engines, real, in CI).

## Tasks

1. **The pins and the check.** A pure function from statement and engine to
   the pinned ids with their tables, and the catalog check with its time
   limit. Unit tests: each engine's plain form; a pin in a subquery and in a
   CTE; two pinned tables on `Trino`; a pin written only in a string literal
   or a comment is no pin; an id over `i64`; no pin.
2. **The sentence** (D2, D4, D7, D8). Route tests with a planted engine error
   and a mocked catalog:
   - `ClickHouse` and `Trino`, version missing: 422, the new sentence, a
     reference, none of the engine's text; the History row says the same;
   - version present: today's default sentence;
   - catalog down: today's default sentence;
   - unknown column with a missing version: the column sentence stays;
   - no pin: the catalog is not called.
3. **The gate.** `ops/g8/g8_time_travel_test.py`: on each engine, run a
   version id the table does not have (check it against the listed ids) and
   require 422 and the exact sentence. This is the proof against the real
   engines and the real catalog.
4. **Docs.** `docs/core/features/time-travel.md`, "Limits to tell a
   customer": a version that has expired cannot be read; the query says so
   and asks for another version (`DATA-85`).

## Build rules (owner, standing)

- **No cargo on this VM** (`build`, `check`, `clippy`, `test`, `fmt`): CI
  runs them. Say *not verified locally* in the handoff.
- One commit per task, in order. Subjects start with `DATA-85`.
- No real hosts, IPs or people's names.

## Out of scope

- The pre-run cost estimate, tiles, downloads and the assistant's own
  wording.
- `DATA-79` (the pin that is left behind when the engine changes).

## Handoff

Developer, 2026-12-21. Branch `fix/data-85-missing-version-says-so`, not pushed
by me.

Commits:

- `ab1574726` tasks 1 and 2 in ONE commit. The pin reader and the catalog
  check have no caller until the route uses them, so a separate task 1 commit
  would need an `allow(dead_code)` that task 2 removes at once.
- `81889dbfd` task 3, the `ops/g8` gate.
- `2d8b02003` task 4, the feature page.

What changed per decision:

- **D1, D5.** New `rust/crates/lakehouse-api/src/routes/query_pin.rs`:
  `pins_in(sql, trino)` reads the pins from the parse (`ClickHouseDialect`:
  every `iceberg_snapshot_id` of a query `SETTINGS`, paired with every raw
  table from `referenced_tables`; `TrinoDialect` after
  `normalize_past_version_clause`: each `VERSION AS OF <id>` with its own
  table). A table-function's or an `INSERT`'s settings are not read. Ids are
  plain digits only; digits over `i64` are `PinnedVersion::OutOfRange`;
  anything else is no pin. Only `bronze.<name>` tables are listed
  (`raw_table_name`, made `pub(crate)`, as are `ALLOWED_SETTING` and
  `sql_rewrite::canonical_object_name`).
- **D1, D6.** `any_version_missing` loads each pinned table with
  `lakehouse_catalog::call` + `rest::load_table_detail` (metadata only) under
  one 5 s `tokio::time::timeout`; a load error or a timeout logs a warning
  (no engine text) and answers "not shown". `OutOfRange` is missing without a
  catalog call.
- **D2, D3.** `upstream_error::VERSION_MISSING_SENTENCE` and
  `version_missing_message(reference)`; status stays 422.
- **D4.** `StatementFailure` gained `unnamed_reference: Option<String>`.
  `clickhouse_statement_sentence` now returns `Option<&str>` (`None` = not
  named), and `statement_failure` / `console_statement_failure` take that
  `Option`, so nothing compares strings. `EngineFailure` carries it too;
  `run_engine_and_record` calls `name_a_missing_version` only for a failure
  with it set and at least one pin. Time limits, Stop, outages and row caps
  never carry it.
- **D7.** `EngineFailure::with_missing_version`: console response and row get
  the new text; for `FailureText::Assistant` only `message` (the row and the
  browser copy) changes, the response (model copy) keeps the engine's trimmed
  diagnosis.
- **D8.** The check is raced against `until_stopped` (polls
  `QueryRun::is_stopped` every 100 ms) in a `tokio::select!`; after it, a
  stopped run returns `EngineFailure::stopped()`.
- **D9.** No migration, no console change, no route.

Tests added:

- `src/routes/query_pin.rs` unit tests: ClickHouse plain, through the
  `icecat_api.` name, subquery, CTE, join with a non-raw table; Trino two
  pinned tables plus an unpinned one, subquery, CTE; pin only in a literal or
  a comment (both engines); non-raw tables; `0` and an id over `i64`;
  non-numeric ids; no pin / unparseable.
- `tests/query_author_exception.rs` (route, planted engine error, mocked
  catalog reused from `tests/bronze_inventory.rs`, whose `token_file`,
  `iceberg_table_json` and `mount_lakekeeper_config` became `pub(crate)`):
  version missing on both engines (response and History row equal, new
  sentence, reference, no engine text); version present; catalog down; id
  over 64 bits with a dead catalog; unknown column with a missing version
  keeps the column sentence and the catalog gets zero requests; no pin gets
  zero catalog requests on both engines.
- `ops/g8/g8_time_travel_test.py`: `step_assert_missing_version_says_so`, on
  the engine the leg proves.

Verification:

- `python3 -m py_compile ops/g8/g8_time_travel_test.py`: ok.
- Cargo (fmt, clippy, test, nextest), `bun`, `docker compose`: **cargo not run
  locally (owner rule); not verified.** Formatting was done by hand.
- The g8 gate: **not verified** (no containers here).

Where I am unsure it compiles or matches the real client:

1. `tokio::select!` is new in this crate (the `macros` feature is on in the
   workspace `tokio`); the future of `any_version_missing` must be `Send`
   inside `tokio::spawn`.
2. `Err(failure) if failure.unnamed_reference.is_some() => failure` (a move
   binding with a guard) in `name_a_missing_version`.
3. The Trino mock answers `POST /v1/statement` with `{"id", "error": {"message",
   "errorCode", "errorName"}}`, copied from `lakehouse-trino`'s own test; the
   ClickHouse mock answers `system.` lookups first, as `query_history.rs` does.
   I could not confirm that a run of `bronze.orders` reaches the engine in
   these tests without a registered upload claim (the principal sits in the
   catalog's tenant, as the other tests in that file do).
4. The catalog mock (`bronze_inventory.rs`'s `iceberg_table_json`) holds one
   snapshot, id `1`; `GET /v1/namespaces/bronze/tables/orders` is the route
   `load_table_detail` calls there too.
5. "Catalog down" uses `http://127.0.0.1:1` with a real token file; I expect
   `lakehouse_catalog::call` to fail fast (one reconnect), not to time out.
6. rustfmt: the import line in `query_pin.rs` and the chained calls are
   formatted by eye; `cargo fmt --check` may ask for small changes.

Skipped: nothing from the plan. A `#[allow]` was not needed.

rustfmt follow-up (PR #904 CI): four layout changes applied as the coordinator gave them, no other change; cargo not run, not verified.

## Review

(planner appends here)

### Review round 1 (planner, 2026-12-21, head `8a83aeb28`)

Diff read against D1–D9 and `AGENTS.md`. No `BLOCKER`, no `SHOULD-FIX`.

- D1, D5: the pins come from the parse with each engine's dialect, and the
  catalog answers. The engine's text is not read.
- D4: `clickhouse_statement_sentence` returns `None` for an unnamed code, and
  `unnamed_reference` carries it. No sentence is compared.
- D6: a catalog that is down, slow or without the table keeps the default
  sentence; there is one 5 s limit for the whole check.
- D7, D8: the model's copy is untouched, and a Stop ends the check.
- Tasks 1 and 2 are one commit: the module has no caller before task 2.
  Accepted.
- Not verified locally (no cargo on this VM). CI on the PR is the check, and
  the `g8-time-travel` legs are the proof against both real engines.
