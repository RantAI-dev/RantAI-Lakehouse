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

(planner fills in)

## Handoff

(developer fills in)
