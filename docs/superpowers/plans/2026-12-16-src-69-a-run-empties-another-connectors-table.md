# SRC-69: a run of one connector empties another connector's Bronze table

Backlog `SRC-69` (P0). QA `LH-SRC-10-51` (retest 2026-11-13, critical). Planner: Opus,
2026-12-16. Base: `origin/main` `5ad4fe826`. Anchors verified at that commit.

## What was seen

- **QA `LH-SRC-10-51`, 2026-11-13.** Runs of one connector overwrote other connectors'
  Bronze tables to 0 rows:
  - MySQL `qa_src10_mysql` emptied `qa_src11_03_mssql_1113`;
  - PostgreSQL `qa_src6_pg_1112` emptied `qa_src10_append_1106`;
  - SQL Server emptied `qa_src6_pg_1112_qa_orders`.

  Every affected table came from a source object named `qa_orders`.
- **Staging data, found 2026-12-16 while planning.** Connector northwind owns
  `bronze.northwind_customers`, read from `public.customers`. Connector qa_p3 replaces
  its own `qa_p3_customers`, read from `qa_p3.customers`, every day at 02:00 UTC.
  - `northwind_customers` snapshots: 91 rows up to 2026-11-23, written by northwind's
    own runs.
  - On 2026-11-24, 11-25 and 11-26, at 02:01 UTC, an `overwrite` set it to 0 rows. Each
    time qa_p3's scheduled run was in progress.
  - Those snapshots have **no** `rantai.author`, so they were not written by the sink's
    own commit for that table.
  - The table has stayed empty since. The wipe has not recurred since 11-26, but
    nothing in the code changed: the cause is still there.

## Cause (read in `dlt` 1.30.0, the version the code location pins)

1. Every Bronze pipeline is `dlt.pipeline(pipeline_name=f"bronze_ingest_{table}",
   dataset_name="bronze")` (`adapters/sink.py::_bronze_pipeline`, ~line 677). The
   dataset is one, by ADR 0004's flat `bronze` namespace, and so is its `_dlt_version`
   folder of stored schemas.
2. The filesystem destination restores a schema in
   `_get_stored_schema_by_hash_or_newest`
   (`dlt/destinations/impl/filesystem/filesystem.py` ~line 1260). When the hash does
   not match, it takes the **newest file of that schema name in the whole dataset**,
   whichever pipeline wrote it.
   - Every SQL connector's source has the same schema name.
   - So `sync_destination()` (`sink.py` ~590, ~663; `history.py` ~407, ~460) can give
     pipeline `bronze_ingest_qa_p3_customers` the schema of
     `bronze_ingest_northwind_customers`, with the `northwind_customers` table in it.
3. A `replace` run then calls `Extract._handle_empty_tables`, which writes an empty
   items file for every table in the schema that records the same resource name and
   got no data in this run.
   - The resource name is the source table's short name, `customers`.
   - So `northwind_customers` is replaced by nothing.

   This mechanism is already documented for one table at `sink.py::empty_table`
   (~line 716).

The cause chain is read from code; it is **not yet reproduced**. Task 1 reproduces it.

## Decisions

- **D1. A Bronze pipeline carries no data table but its own.**
  - Before every `dlt` run or extract that a Bronze pipeline makes, every table in every
    schema the pipeline holds is removed from that schema, except:
    - the pipeline's own table (`bronze_table_name`);
    - `dlt`'s own tables (names starting `_dlt_`).
  - The removal is in memory, before the run. The run then stores the cleaned schema,
    so a mixed schema also stops spreading.
  - Nothing is removed from Iceberg or the catalog: this only edits what the pipeline
    believes it owns.
- **D2. Unchanged:** the dataset (`bronze`, ADR 0004), the pipeline names, and the
  schema names. Renaming them would orphan every table's stored state (cursors,
  markers) on staging and at customers.
- **D3. Logged, not silent.**
  - When D1 removes a table, it logs one warning, `SRC-69: …`, with the pipeline's
    table and the names removed. The log only, never a response.
  - A removal means a schema was mixed, which an operator should be able to see.
- **D4. No automatic repair.**
  - An emptied table is refilled by its own connector's next run (replace) or a
    refresh.
  - On staging, the planner reruns northwind after deploy.

## Tasks (developer)

1. **Reproduce first (test only, one commit).**
   - Write a loader test in the `lab` harness (`test_load_modes_measurement.py`; see how
     `test_sink_drop_columns_modes.py` uses it) with a full-sentence name, e.g.
     `test_src_69_a_replace_of_one_bronze_table_never_empties_another_tables_with_the_same_resource_name`.
   - The shape:
     1. Two target tables, `t_one` and `t_two`, each loaded through `load_via_sink` with
        a `replace` plan from a source whose resource has the **same name** (for example
        the same SQLite table through `_items_source`, or two `dlt` resources both named
        `customers`).
     2. Load `t_one`, then `t_two`.
     3. Make `t_one`'s pipeline lose its local copy, as a recreated container does (a
        fresh `pipelines_dir`, or remove its working folder), so its next run restores
        from the bucket.
     4. Run `t_one` again.
   - Assert `t_two` still has all its rows.
   - The test must fail on the current `sink.py`. The planner pushes this commit alone,
     so CI shows it red.
   - If you cannot make it fail by any such sequence, **stop and report**, with what you
     tried. Do not write the fix against an unreproduced cause.
2. **Fix (second commit).**
   - Add one helper in `adapters/sink.py` (grep first, rule 4; none exists today), e.g.
     `_keep_only_own_table(pipeline, bronze_table_name)`, implementing D1 and D3.
   - Call it right before each `dlt` run or extract of a Bronze pipeline and after any
     `sync_destination()` that precedes it:
     - `load_via_sink` before `pipeline.run` (~line 1351), and before
       `_drop_left_out_columns`;
     - `history.py`'s `pipeline.run` (~line 526) and its load path;
     - any other `pipeline.run`/`extract` on a `bronze_ingest_*` pipeline you find by
       grep.
   - Name each call site in the commit body.
   - Cite `SRC-69 (QA LH-SRC-10-51)` at the helper and the call sites.
3. **Unit test for the helper** (in `test_typed_load.py` or a new test file, no
   network):
   - a schema holding the own table, another data table and `_dlt_*` tables keeps only
     the own table and the `_dlt_*` ones;
   - an already clean schema is left unchanged, with no warning.
4. **Handoff entry** at the end of this plan: the commits, what you ran (only
   `py_compile`), and that the tests are *not verified* locally.

Rules for the developer: no cargo, pytest or builds on this machine (owner rule). CI
verifies. Do not push and do not open a PR; the planner does both.

## Out of scope

- Renaming the dataset, pipelines or schemas (D2).
- Repairing data (D4).
- The other group-D findings.

## Verification

CI:
- `dagster-loader-tests`: task 1's test is red on the test-only commit and green after
  the fix.
- `dagster-unit-tests`.

After merge and deploy:
1. Rerun northwind on staging and confirm `northwind_customers` has its rows.
2. Let qa_p3's 02:00 run pass and confirm `northwind_customers` still has them.
3. Retest QA `LH-SRC-10-51`: two connectors with a same-named source table, both
   replace, and run each in turn; neither table empties.

## Handoff

Developer, 2026-12-16. Branch `fix/src-69-run-empties-other-table`, one PR slice.

Commits (plan order):
- `47e81d156` task 1, reproduction only: `test_sink_src_69_other_tables.py::test_src_69_a_replace_of_one_bronze_table_never_empties_another_tables_with_the_same_resource_name`.
- `3847b12d3` tasks 2 and 3: `sink._keep_only_own_table`, its two call sites, and `test_sink_keep_only_own_table.py` (four tests).

Call sites of `_keep_only_own_table`: `sink.py::load_via_sink` (before `_drop_left_out_columns` and
`pipeline.run`) and `history.py::ensure_columns` (before its `pipeline.run`, lazy import because `sink`
imports `history`). `clear_table`, `empty_table` and the `_forget_*` helpers run no data resource, so
they have none.

Reproduction reasoning (read in `dlt` 1.30.0, not run): `t_one` then `t_two` are loaded, each by its own
pipeline, both from a `sql_database` resource named `items`, so the newest stored schema `sql_database`
is `t_two`'s and holds only `t_two`. `DLT_DATA_DIR` is then pointed at an empty directory (a recreated
container) and `t_one` is replaced again: `_sync_destination` restores the state of `bronze_ingest_t_one`,
finds it changed, and downloads the schema by name (`_get_stored_schema_by_hash_or_newest`), which is
`t_two`'s; `Extract._handle_empty_tables` then truncates `t_two`, a seen-data table of resource `items`
with no items in this run.

Ran: `python3 -m py_compile` on the files touched, nothing else. **Not verified**: every test (the
new loader test must be red on `47e81d156` and green on `3847b12d3`; the unit tests; the existing
suite, whose stand-in pipelines hold `schemas: dict = {}` and so pass through the helper unchanged),
`ops/lint/check_intra_package_imports.py`. No cargo, pytest or build run, per the owner rule.

Open points for the reviewer: `_forget_table_state` and `_forget_cursors` (pipeline_drop) store the
schema as restored, before the helper cleans it, on the `clear_table`/refresh path; no data is
truncated by that, but a mixed schema can be written once more there.

CI fix: `test_sink.py::_FakeSchema` (the only fake schema in the tests) now carries a real `naming` and a `drop_tables`, which `_keep_only_own_table` reads; the helper is unchanged. Not verified locally.
