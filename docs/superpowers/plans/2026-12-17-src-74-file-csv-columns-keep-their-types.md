# SRC-74: a CSV read from S3 or SFTP loads with the types its preview shows

Backlog `SRC-74` (P2). QA `LH-SRC-6-46` (SFTP) and `LH-SRC-6-51` (S3), both Minor, retest
2026-11-12/13. Planner: Opus, 2026-12-17. Base: `origin/main` `e43a0c725`. Anchors verified at
that commit. Branch `fix/src-74-file-csv-types`.

## The finding

A connector reading a CSV file from SFTP or S3 creates its Bronze table with every column as
text. `order_id` and `amount` are `varchar` in Bronze. The Table finder's preview of the same file
lists them as `integer` and `number`, and it says "Types are inferred from a sample: they are what
the first load will create". The same `qa_orders` from Postgres or SQL Server lands as
`bigint`/`decimal`.

## Cause

Both adapters hand the load `csv.DictReader` rows, and in those every value is a Python `str`:

- `dagster/dispar_orchestrate/adapters/files.py:128` (S3);
- `dagster/dispar_orchestrate/adapters/sftp.py:74-75` (`_rows_from_csv`, used at `:160`).

dlt then types every column `text`. The preview types the same cells with
`discover.infer_text_type` (`dagster/dispar_orchestrate/discover.py:401-434`, vocabulary in the
module doc at `:64-71`, CSV head at `:494-510`). The load never calls it.

## Decisions (planner)

- **D1. One inference for preview and load.**
  - The load types each CSV column with `discover.infer_text_type`, the function the preview
    uses. It goes over **every** value of the file, not a sample. A load already reads the whole
    file into memory: the files adapter's 256 MiB cap is at `files.py:55-60`, and SFTP reads
    eagerly.
  - Move the CSV typing into a small shared helper both adapters call, for example
    `adapters/csv_types.py`. Do not write a second inference: grep first (AGENTS rule 4).
  - If `discover` imports adapters (it does, `discover.py:101`), put the helper where neither
    import becomes circular, and say where in the module doc.
- **D2. What each type becomes.**

  | Inferred | Value written | Bronze type |
  |---|---|---|
  | `integer` | Python `int` | `bigint` |
  | `number` | Python `float` | `double` |
  | `boolean` | `bool` (`true`/`false`, any case) | `boolean` |
  | `date` | `datetime.date` | `date` |
  | `timestamp` | `datetime.datetime` (UTC when the text has an offset; naive otherwise, as dlt stores a naive one) | `timestamp` |
  | `string` | the text, unchanged | text |

  A blank cell in a typed column is `None`. A blank cell in a `string` column stays `""`, as
  today. That matches the signed upload decision that an empty text cell stays an empty string.
- **D3. Money stays `number` → `double`, as the preview says.** The preview vocabulary has no
  decimal for a CSV cell, and the AC is that the table matches the preview. A decimal type for CSV
  is out of scope (D7).
- **D4. An existing Bronze table keeps its column types.**
  - Tables made before this change, such as `qa_src6_sftp_orders` and `qa_src6_s3_orders`, hold
    `varchar` columns. A later load must keep working and must not change those types.
  - Find how the sink writes a value whose Python type differs from the Iceberg column (in
    `adapters/sink.py` and `load_via_sink`). If it does not already cast an `int` to the table's
    `string` column, the adapter casts back to text for a column the existing table holds as
    text.
  - Prove both cases with a test: a new table gets `bigint`, and an existing text column takes
    the same file without error, keeping the text. "What the first load will create" is exactly
    this rule.
- **D5. A value that does not fit fails the table, honestly.** Within one file the type is
  inferred from all its values, so every value fits. Across loads, with the table already typed
  `bigint` and a new file whose column is not all integers, the load must not write nulls or
  silently re-type the column.
  - Use the existing schema-change path if it covers this: `SRC-8`, `column_gate.py`, a type
  change waiting for a decision.
  - If it does not, raise a clear classified failure naming the column and its type. Never
    include the cell's value; it may be data the log must not hold.
  - Say in the handoff which path it took, with the test.
- **D6. The preview text stays.** "Types are inferred from a sample: they are what the first load
  will create" (`src/features/connectors/table-finder.tsx:271`) becomes true. No console change.
- **D7. Out of scope.**
  - The Rust preview's own `infer_type` (`rust/crates/lakehouse-api/src/connector_listing.rs:446-480`).
    It has the same vocabulary and is left as it is.
  - Decimal types for CSV.
  - Formats other than CSV, which these adapters refuse today.
  - Changing existing tables' types.

## Tasks (one commit each, in this order)

1. **Shared CSV typing helper and its unit tests.**
   - Given header and rows, it returns typed rows per D1 and D2.
   - Cases to test: all-integer `order_id`; `amount` with decimals; a blank cell is `None`; a
     `string` column keeps `""`; booleans in any case; dates; timestamps with and without an
     offset; a column with one non-number value stays text.
   - Test names are full sentences, and there is no network.
2. **S3 adapter (`files.py`) and SFTP adapter (`sftp.py`) use it.** Update their tests
   (`test_adapters_files.py`, `test_adapters_sftp.py`): a `qa_orders`-shaped CSV gives `int` and
   `float` values.
3. **D4 and D5 at the sink or adapter boundary**, with a loader-level test.
   - Look at `test_sink*.py` and the loader tests that use a real local Iceberg, for example
     `test_sink_src_69_other_tables.py`, for the pattern.
   - A new table from a typed CSV is `bigint`/`double`.
   - A table whose column is already `string` takes the typed file and keeps `string`.
   - D5's mismatch is shown as decided.

## Verification

**No builds or tests on this VM** (owner rule): no pytest, no cargo, no bun. Use only git and
file reads and edits. CI on the PR is the verification: the Dagster unit and loader tests. The
handoff says *not verified locally* for each check.

## Retest (planner, after merge and deploy)

`LH-SRC-6-46` and `LH-SRC-6-51`:

1. The SFTP kit container must be running (it was stopped on 2026-12-17).
2. Add a new target from `qa_orders` on each connector (a new Bronze table, per D4), run it, and
   check in Trino that `order_id` is `bigint`, `amount` is `double`, and the rows equal the
   source's unique `order_id`s.
3. Check that the old `varchar` tables still load.

## Review

Round 1 (planner, head `eade5ca12`). No `BLOCKER` or `SHOULD-FIX` is open.

- D1: `infer_text_type` moved to `adapters/csv_types.py` byte for byte, and `discover.py` imports it back, so the preview and the load share one inference. The import graph has no cycle (`check_intra_package_imports.py` passes).
- D2/D3: the load converts with the standard library, and a column whose values it cannot read stays text. This is stricter than the preview, which never makes the load guess. The preview's looser patterns stay as D7 left them.
- D4: `sink.held_column_types` returns pyiceberg's type names. A column the table holds as text takes the file's own text, so the QA tables made before this change keep loading unchanged.
- D5: `ColumnTypeMismatch` is raised by `for_table` before `load_via_sink`, and it is classified in `_run_one_object`. Its message holds the column name and the two type names, never a cell value.
- Note: a `decimal` column held by a table matches no file type, so such a load fails with `ColumnTypeMismatch` instead of writing a guess. This is acceptable under D7, which leaves decimals out of scope.
- CI on PR #869, run on `eade5ca12`: every check passes, including `Dagster · unit tests` and `Dagster · loader tests`. Two `G8 (${{ matrix.engine }})` entries are red, but they come from the earlier plan-only run and failed in 0 s before any job started. The same G8 jobs pass on this head.

## Handoff

Developer: Sonnet. Branch `fix/src-74-file-csv-types`, base `origin/main` `e43a0c725`. One slice.

### Commits

- `84bc11af8` SRC-74 fix(ingest): one CSV type inference for the preview and the load (Task 1)
- `2df24df54` SRC-74 fix(ingest): the S3 and SFTP adapters hand the load typed CSV cells (Task 2)
- `228f5d265` SRC-74 fix(ingest): an existing table keeps its types, a value that does not fit fails (Task 3)

### How each decision was built

- **D1.** `adapters/csv_types.py` owns `infer_text_type` (moved from `discover.py`, which imports it back
  under the same name, so there is one inference; the helper cannot live in `discover.py` because that
  module imports the adapters). `typed_rows` types each column over every value of the file(s).
  `files.py` and `sftp.py` return `csv_types.CsvRows`, a lazy iterable, so the S3 read still happens
  when the load first asks for rows, inside the load's pinned resolution.
- **D2.** `csv_types._convert`: `int`, `float`, `bool`, `date`, `datetime` (UTC with an offset, naive
  without); a blank cell of a typed column is `None`, of a `string` column stays `""`.
- **D3.** Money stays `number` (`float`, `double`); no decimal.
- **D4.** `sink.held_column_types` reads the table's Iceberg column types; `ingest_factory._load` passes
  them to `CsvRows.for_table`. A column the table holds as `string` gets the file's ORIGINAL text, not a
  typed value cast back (a cast back would turn `007` into `7`).
- **D5.** Own path, not the `SRC-8` one: for `files` and `sftp` the schema observation runs after the
  load and holds nothing back, so it cannot stop a load. `csv_types.ColumnTypeMismatch` (column and the
  two types, never a value) is raised when the rows are prepared, before `load_via_sink` writes or clears
  anything; `_run_one_object` records it `rejected` (added to its fixed-message `except`). Tests:
  `test_adapters_csv_types.py` (pure rules), `test_ingest_factory.py` (wiring, the `rejected` record),
  `test_sink_src_74_csv_types.py` (loader, local catalog).

### Where the code departs from the plan's wording, or the plan did not say

- The preview's patterns match `2026-13-01` as a `date`, `int()` reads `1_000`, and an `integer` can exceed
  64 bits. The load keeps such a column as text when a value cannot be read as the inferred type (and when
  a `timestamp` column mixes values with and without an offset). The preview in those cases still says
  `date`/`integer`/`timestamp`; `discover.infer_text_type` was not changed (out of scope, D7). A follow-up
  could make the inference validate by parsing. `1_000` is read as the integer 1000 by both.
- D4: "find how the sink writes a value whose type differs from the column" was NOT measured (no test
  runs allowed here). The cast is done before the sink instead, from the original text, so the result does
  not depend on what `dlt` would do with an `int` in a text column.
- The whole file is held as text rows before typing (a column's type needs all its values), on top of the
  bytes already in memory: more than before for a file near the 256 MiB cap. Not measured.

### Commands run

- `python3 -m py_compile` on every changed `.py` file: no output, exit 0.
- `python3 ops/lint/check_intra_package_imports.py`: `OK: all intra-package dispar_orchestrate imports resolve`.
- `git status` before each commit: only the files of the task.

### Not verified

- **pytest (no local test runs by owner's rule; CI verifies).** The new and changed tests were never run:
  `test_adapters_csv_types.py`, `test_adapters_files.py`, `test_adapters_sftp.py`, `test_ingest_factory.py`
  (three new tests at the end), `test_sink_src_74_csv_types.py` (marker `loader`, runs in
  `dagster-loader-tests`), and `test_discover.py` (unchanged, depends on the moved function).
- No cargo, bun, docker. No real Iceberg, SFTP or S3 run; the QA retest below is the planner's.
