# `BLD-17` (`BLD-1` part 3): publish a step as its own table, choose what a run does when the columns change, and check quality rules before publishing

Planner and reviewer: Claude Opus. Nobody reviews their own slice
(`AGENTS.md`).

| Slice | Branch | What | Developer |
| --- | --- | --- | --- |
| S1 | `feat/bld-17-publish-api` | Migration `0163`, the store, the compiler's published statements, the save checks, the compile answer, the publish check route, the quality gate, lineage and order, the assistant, the orchestrator's two-phase write, the `g7` case | A non-Opus developer (Flash model, `AGENTS.md`) |
| S2 | `feat/bld-1-console-finish` | The console half: contracts, the publish section on a step, the column-change choice and blocking-rules list on the Output pane, the switch on a quality rule, the read view and the flow. Built with the pipeline-as-text slice (`2026-11-13-bld-1-part-1-pipeline-as-text.md`) on one branch, because the text form must hold `published` and `onColumnChange` | A separate Opus developer agent (the text tab is new UI, `AGENTS.md` 2026-11-04) |

**Why two pull requests.** The API slice is safe alone: a console that does
not know `published` or `onColumnChange` sends neither on save, and the update
route keeps both as stored when they are absent (S1-T3), so a pipeline the
assistant publishes between the two merges is not damaged by a save from the
part 2 editor. S2 codes against the wire shape in D2 and D4; it is merged
after S1.

## 0. Re-anchored 2026-11-29 (read this first)

This plan was written at `fd325da69` (commit `762e18eea` on
`origin/bld-17-publish-step`) and is re-anchored here at **`origin/main`
`dc11cb958`**. Every `file:line` in section 4 was read at `dc11cb958`. What
moved since, and what it changes:

- **`BLD-19` (#707), `BLD-20` (#703), `BLD-21` (#680) are merged.** The old
  findings F1 to F3 are fixed. This plan **reuses** their helpers and adds no
  second copy (rule 4): the Gold zone is canonicalised to `serving`
  (`canonicalize_input_zones`, `validate_target_zone`,
  `authored_factory._canonical_clickhouse_zone`); the output name rule is
  `validate_target_table` (`TARGET_TABLE_REFUSED`); one pipeline per table is
  `assert_output_table_unclaimed` in the store. The old `writers_of` function
  is dropped: the BLD-20 guard is generalised to every table a pipeline writes
  (S1-T1, P3).
- **`BLD-12` (#715) is merged.** The output is now written by
  `dagster/dispar_orchestrate/incremental_write.py`, `write_incrementally`,
  with three strategies (full rebuild with `EXCHANGE TABLES`, `append` with
  `INSERT INTO live SELECT * FROM staging`, `partition_replace` with
  `ALTER TABLE … REPLACE PARTITION … FROM staging`). Every strategy stages into
  `__staging_<table>` first. That staging table is still the one point where
  the columns and rules can be checked while readers see the old rows, so the
  gate now sits **inside** each strategy: S1-T9 splits the writer into a
  prepare phase (decide, stage, fill) and a commit phase (the one statement
  that makes rows live), and the op checks between them. P16 says what a rule
  checks under `append`/`partition_replace`. `BLD-12`'s self-healing
  `schema_changed` full rebuild stays, but only runs when `onColumnChange`
  allows the change (the check runs first).
- **`DATA-66` (#742) is merged.** After the write the op calls
  `iceberg_sync.request_iceberg_sync(zone, table, log)` (never raises). It is
  called once per table the run **published**, output then published tables,
  and never for a run that was not published (P17).
- **`BLD-14` (#633) is merged.** The re-upload chain and the lag sensors match
  "A writes what B reads" through `_pipeline_target` (`authored_factory.py:1565`,
  used at `:1706`, `:1714`, `:1854`). S1-T9 adds `_pipeline_outputs` and every
  one of those sites uses it, so a pipeline reading a published table is
  downstream everywhere.
- **Migration number:** `0162_data66_iceberg_sync_mode.sql` is the highest on
  `main`; this slice adds **`0163`**. No open PR adds a migration (checked
  `gh pr list --state open` on 2026-11-29). Recheck `ls rust/migrations`
  before the PR opens; if `0163` is taken, use the next free number and say so
  in the handoff.
- **Routes moved files.** The compile route is registered in
  `routes/authored_pipelines_routes.rs:34`; its policy row is
  `src/policy/pipelines.rs:47`; its two-way auth test is
  `tests/route_auth/pipelines.rs:203`; the route snapshot fixture is
  `tests/fixtures/route_policy_snapshot.txt`.
- **The compile answer already carries BLD-12's fields** (`kind`,
  `incrementalColumn`, …, `authored_pipelines.rs:2357-2368`). D4 adds to it.
- **`DATA-57` (#629) is merged:** every compiled statement is noted for column
  lineage (`note_pipeline_sql`, `authored_pipelines.rs:2355`). Published
  statements are **not** noted (P8); column lineage of a published table is a
  follow-up.
- **No open PR touches a file of this plan** (2026-11-29: the open PRs are
  dependabot, #621 `SRC-48` and #750 `AI-16`, which touch none of them).

## 1. Why

- **A step cannot be reused.** A pipeline writes one table, the last step's
  result. A cleaned table that two pipelines need is built twice, or a second
  pipeline is made only to write it.
- **A run takes whatever columns the last step returns.** Nothing compares
  the staged columns with the live ones before the swap. Under a full rebuild
  a removed or retyped column reaches every dashboard silently; under
  `BLD-12`'s incremental strategies the writer silently falls back to a full
  rebuild (`schema_changed`, `incremental_write.py:620-624`), with the same
  effect.
- **Quality rules run after the data is live, and never block.** After
  `run-finished`, `quality_load::spawn_pipeline` (`routes/pipelines.rs:2947`)
  runs the target table's `on_load` rules in the background (`run_on_load`,
  `routes/quality.rs:1816`). A failed rule opens an incident; the bad rows are
  already served.

What the code already gives us:

- The compiler can stop at any step: `compile(inputs, steps, up_to, ..)`
  (`pipeline_compile.rs:205`). That is a published table's statement, put
  through the same access rewrite as the output.
- Every write strategy fills `__staging_<table>` before it touches the live
  table (`incremental_write.py:324` `_staging_name`).
- A quality check's SQL takes its `FROM` as a parameter (`check_sql`,
  `quality.rs:486`), and `catalog_source::clickhouse_source`
  (`routes/catalog_source.rs:111`) resolves any `db.table` to a `ReadSource`
  with its columns.

Finding still open, fixed here: **F4. The first full-rebuild run creates the
live table before its rows exist** (`_full_rebuild`'s
`CREATE TABLE IF NOT EXISTS`, `incremental_write.py:362-367`, before the
staging insert). With checks before publishing, a first run that fails its
checks would publish an empty table. S1-T9 moves that create into the commit
phase, after the check.

## 2. Decisions

The product owner's, by number on the feature page: 3 (reads as its author,
so masking carries into every table a run writes), 9 (order between pipelines
is derived from the inputs), 11 (publishing a step is part 3), 14 (an edit
moves who it reads as). Spec, part 3 rows: "A step can be published as a
table other pipelines read"; "A choice of what a run does when the columns
change; quality rules before the output is published".

**P1 to P18 are planner defaults.** The product owner authorised proceeding
with reasonable planner defaults on 2026-11-29 ("hajar bld 1 itu sampe kelar
gaboleh ada kesisa": finish all of `BLD-1`, leave nothing), documented on the
feature page as decisions 28 to 45 for acceptance; the owner may still change
any of them at acceptance.

| # | Question | Planner default |
| --- | --- | --- |
| P1 | Which steps can be published | Any step except the last (the last one is the output table already). At most **5** published steps per pipeline, each to one table |
| P2 | The published table's layer and name | Silver or Gold (Gold stored as `serving`, `BLD-19`), never Bronze. The editor proposes the output's zone and the name `<output table>_<step name>` (cut to 48 characters); the user may change both |
| P3 | Name rules and uniqueness | The output name rule (`validate_target_table`, `BLD-21`). Refused at save when it is the pipeline's own output, one of its inputs, another published table of the same pipeline, or a table **any other pipeline** writes as output or as a published step (the `BLD-20` guard, generalised) |
| P4 | Who may read it | The same as any new Silver or Gold table: no automatic grant. It is computed as the pipeline's author, so a column masked for the author is masked in it (decision 3) |
| P5 | How it is built | Each run computes the published step as its own statement (the pipeline up to that step), through the same access rewrite. The step's work is done twice per run. Reading the published table back instead is a later item |
| P6 | All or nothing | Every table of a run is staged first, then checked once, then made live, output first. If any table fails a check, **no** table of that run is published. The commits are one per table; a crash between two commits can leave one table new and another old (no multi-table transaction in `ClickHouse`) |
| P7 | Unpublishing, deleting | Turning publishing off, or removing the step, leaves the table as it was; it stops being refreshed. Deleting the pipeline leaves it too (as it leaves the output). The editor says so |
| P8 | Lineage and order | A published table is an output of its pipeline everywhere the product asks "which pipeline writes this table": table lineage (an edge from every input), target lag (downstream, readers, cycles), the re-upload chain (`BLD-14`), and the quality follow-up after a run. No column lineage for it yet |
| P9 | What a run can do when columns change | Three choices, per pipeline, for every table it writes: **Stop the run** (`fail`: any column added, removed or retyped), **Allow new columns** (`add`: added is fine; removed or retyped stops the run), **Take the new columns** (`replace`: the behaviour before this change). Compared by name and exact type; order is ignored. A table's first run never stops |
| P10 | The default | Pipelines that exist keep `replace`, so they run as before (`BLD-1-AC9`). A new pipeline, from the console, the text form or the assistant, starts with `add` |
| P11 | Which quality rules block | A rule marked **"Stop pipelines from publishing this table when this check fails"** (`blocksPublish`, off by default; changing it needs `governance:write`, like any rule edit). Severity does not decide. Only a **failed** verdict blocks; a warning does not |
| P12 | A blocking rule that cannot be checked | Stops the publish (fail closed): its column is missing from the new rows, or the evaluator cannot read the check. A rule whose threshold does not parse cannot be marked blocking (refused at save), nor can a rule on a Bronze table |
| P13 | What the user sees | The run fails and each table keeps its last version. The failure carries one fixed sentence naming the table and why (D6). The verdict goes into the rule's run history as run by the pipeline and opens an incident like any failed rule. The usual failed-run alert fires. The Output pane lists the blocking rules a run will check |
| P14 | A run that is not published | Counts as a failed run (failure streak, alerts, the run list), not retried: the same rows give the same answer |
| P15 | The assistant | `create_pipeline` gains `published` and `onColumnChange`; `draft_quality_rule` gains `blocksPublish`. Same AI-team review as parts 1 and 2 |
| P16 | Rules on an incremental output (`BLD-12`) | Under `append` or `partition_replace` a blocking rule checks **the rows the run is about to add or replace** (the staged batch), not the whole table. A run whose staged batch is empty publishes nothing on that table and checks no rule on it (the column check still runs). A rule about the whole table's size (`rows >= N`) is therefore meaningful only on a full rebuild; the Output pane and the feature page say so |
| P17 | Incremental settings and Iceberg sync for published tables | A published table is always a full rebuild (the output's `kind`/strategy apply to the output only). After each table is made live, the op asks for its Iceberg sync (`DATA-66`); a run that was not published asks for none |
| P18 | `onColumnChange` and `BLD-12`'s self-healing rebuild | The column check runs before any commit. Under `fail` or `add` a removed or retyped column stops the run before `BLD-12`'s `schema_changed` fallback can run; under `replace` (or an added column under `add`) the fallback runs as today |

### The shapes these give

- **D1. Stored shape.** `pipeline_definition` gains three columns (migration
  `0163`, S1-T1): `published JSONB` (the list as sent, zones canonicalised),
  `published_tables TEXT[]` (their `zone.table` locations, for the readers
  that match tables, the way `input_tables` serves inputs), and
  `on_column_change TEXT` (`fail`, `add`, `replace`). `quality_rule` gains
  `blocks_publish BOOLEAN`.
- **D2. Wire shape.** On the definition (`GET /api/pipelines/{id}`,
  `POST /api/pipelines`, `PUT /api/pipelines/{id}`, the version snapshot,
  `GET /api/pipelines/runnable`):

  ```json
  { "published": [ { "step": "paid", "zone": "silver", "table": "orders_paid" } ],
    "onColumnChange": "add" }
  ```

  `step` names a step exactly. On the pipeline row:
  `publishedTables: ["silver.orders_paid"]`. On a quality rule:
  `blocksPublish: true`.
- **D3. Create and update.** Create: `published` absent means none;
  `onColumnChange` absent means `add` (P10). Update: either field absent keeps
  what is stored. Restore of a version restores both; a snapshot written
  before `0163` restores none and `replace`. Generate and draft → ready
  (`BLD-13`, #702) run the same checks as create.
- **D4. The compile answer** (`POST /api/pipelines/runnable/{id}/compile`)
  keeps every field it has and adds:

  ```json
  { "published": [ { "step": "paid", "zone": "silver", "table": "orders_paid",
                     "sql": "<rewritten as the author>", "readsIceberg": true } ],
    "onColumnChange": "add" }
  ```

  Each published `sql` is `compile(inputs, steps, Some(step), ..)` then the
  same gate and rewrite as `sql`. `readsIceberg` per entry is whether any
  input **that statement reads** is Bronze (it may differ from the output's).
  A refusal of any of them refuses the whole compile (422, `published[i]`
  named), as the output's does.
- **D5. The publish check** — a new route
  `POST /api/pipelines/runnable/{id}/publish-check`. Body:

  ```json
  { "runId": "<dagster run id>",
    "staged": [ { "zone": "silver", "table": "orders", "mode": "full", "rows": 120 },
                { "zone": "silver", "table": "orders_paid", "mode": "full", "rows": 80 } ] }
  ```

  `mode` is `full`, `append` or `partition_replace` (the strategy the writer
  chose this run, after `BLD-12`'s fallbacks); `rows` is the staged row count.
  Same callers as compile (a service identity or a Platform Admin; same
  `pipeline:read` floor). The API derives every table the pipeline writes
  (output, then published in list order) from the **stored** definition; a
  `staged` list that is not exactly that set is refused (422, fixed
  sentence; fail closed). For each table: reads the staging table's and the
  live table's columns, applies P9, then (unless P16 skips it) evaluates the
  blocking rules against the staging table. Answers:
  - `200 {"publish": true}`;
  - `200 {"publish": false, "reason": "<D6 sentence>"}` at the first table
    that fails;
  - `400` no `runId`; `403` not a service identity or admin; `404` unknown
    pipeline; `409` no author (same as compile); `422` a `staged` list that
    does not match;
  - `503` when `ClickHouse` or Postgres cannot be read (`upstream_error`; the
    orchestrator retries; after its retries the run fails and nothing is
    made live).

  A staging table that does not exist answers `publish: false` with
  `STAGING_MISSING` (fail closed).
- **D6. The sentences** (fixed text in `pipeline_publish.rs`; the column and
  rule names are the customer's own metadata, never engine text):
  - `"{zone}.{table} was not published: columns changed ({detail}). It keeps its last version. Change the steps, or allow the change under Output."`
    where `{detail}` is any of `removed: a, b`, `added: c`,
    `type changed: d`, joined by `; `, each list cut at 10 names with
    `and N more`.
  - `"{zone}.{table} was not published: quality rule \"{rule}\" failed ({value}; expected {threshold}). It keeps its last version."`
  - `"{zone}.{table} was not published: quality rule \"{rule}\" could not be checked against the new rows. It keeps its last version."`
  - `STAGING_MISSING = "the new rows were not found; nothing was published"`.
  - `STAGED_MISMATCH = "the tables the run staged are not the tables this pipeline writes; nothing was published"`.
  - At save: `published[i].step`: `"this names no step of this pipeline"`,
    `"the last step is the output table already"`,
    `"this step is published already"`;
    `published[i].table`: `TARGET_TABLE_REFUSED` (`BLD-21`),
    `"this table is already the output or an input of this pipeline"`,
    `"this table is already published by another step"`;
    a table another pipeline writes: the `BLD-20` 409, with its key;
    `published`: `"a pipeline may publish at most 5 steps"`;
    `published[i].zone`: `BRONZE_TARGET_REFUSED` (`authored_pipelines.rs:497`)
    or the zone sentence `validate_target_zone` gives;
    `onColumnChange`: `"onColumnChange must be fail, add or replace"`.
  - On a rule: `"only a check with a threshold the evaluator can read can stop a pipeline from publishing"`,
    `"a Bronze table's rule cannot stop a pipeline from publishing"`.

## 3. Security rules (conditions, not options)

1. Every published statement is compiled by the API and goes through the
   tenant gate and `check_and_rewrite` as the pipeline's author, at save and at
   every compile — exactly the output's path (`authored_pipelines.rs:2324-2345`).
   The orchestrator still builds no SQL but table names, which it checks with
   `_is_safe_ch_identifier` (`authored_factory.py:319`).
2. The publish check runs the quality SQL as the platform user, as every
   quality evaluation does today, returning aggregates only. Only the
   orchestrator's identity or a Platform Admin reaches it (the handler-level
   narrowing of `compile_pipeline`, `authored_pipelines.rs:2288-2296`, moved
   into one `pub(crate)` helper both call).
3. No upstream error text in any answer: a failed `ClickHouse` read is 503
   through `upstream_error`; the D6 sentences are built from fixed text and
   stored names only. `tests/sec11_guard.rs` must stay green.
4. Table names in the `ClickHouse` text come only from values that passed
   `validate_target_table`/`valid_name` and the zone allowlist, formatted
   between backticks; the staging prefix is a constant.

## 4. Anchors (`origin/main` at `dc11cb958`)

Rust, `rust/crates/`:

- `lakehouse-store/src/pipelines.rs`: `Pipeline` `:61` (`input_tables` `:102`);
  `PipelineInput::location` `:279`; `PipelineStep` `:300`;
  `DefinitionColumns` `:503`; `definition_columns` `:523`;
  `AuthoredDefinition` `:621`; `PipelineRow` `:667`; `PIPELINE_COLUMNS`
  `:788` (and every `query_as` listing it); `PipelineDefinitionSnapshot`
  `:821`; `get_definition` `:1302`; the BLD-20 guard
  `canonical_output_zone`/`normalize_output_table`/`output_table_conflict`/
  `assert_output_table_unclaimed` `:1367-1478`; `CreatePipelineInput` `:1535`;
  `create_pipeline` `:1645` (guard call `:1706`); `UpdatePipelineInput`
  `:1770`; `update_pipeline` `:1919`; `restore_pipeline` `:1942` (guard call
  `:2018`); `RunnablePipeline` `:2192`; `targets_for_conn` `:2772`;
  `lag_reader_predicate` `:3054`; `lag_pipelines_without_readers` `:3134`;
  `upstream_downstream_pipelines_conn` `:3171`; `find_target_lag_cycle_conn`
  `:3322`.
- `lakehouse-store/src/governance.rs`: `QualityRule`, its row,
  `CreateQualityRuleInput`, `UpdateQualityRuleInput`, `create_quality_rule`,
  `update_quality_rule`, `list_quality_rules` (grep the names; the file moved
  little).
- `lakehouse-api/src/pipeline_compile.rs`: `OUTPUT_IS_INPUT` `:169`; `compile`
  `:205`; `is_legacy_shape` `:302`; `validate_and_compile` `:322`.
- `lakehouse-api/src/routes/authored_pipelines.rs`: `BRONZE_TARGET_REFUSED`
  `:497`; `validate_target_zone` `:520`; `TARGET_TABLE_REFUSED` `:534`;
  `validate_target_table` `:551`; `validate_materialization` `:611`;
  `canonicalize_input_zones` `:1305`; `definition_rejection` `:1473`;
  `catalog_db` `:1479`; `pipeline_actor` `:1503`; `check_and_rewrite` `:1574`;
  `save_check_compiled` `:1683`; `compile_and_save_check` `:1768`;
  `compile_pipeline` `:2283-2370`; `UpdateBody` `:2375`; `update` `:2473`;
  `delete` `:2643`; `restore_version` `:2787`.
- `lakehouse-api/src/routes/authored_pipelines_routes.rs:22-40`: the compile
  router.
- `lakehouse-api/src/routes/pipelines.rs`: `CreatePipelineBody` `:3184`;
  `create` `:3278`; `run_finished_event` calls `spawn_pipeline` `:2947`
  (**not touched**).
- `lakehouse-api/src/routes/quality.rs`: `parse_threshold` `:360`; `check_sql`
  `:486`; `Verdict` `:553`; `ensure_table`/`record_run` `:713`/`:742`;
  `resolve` `:953`; `RunError` `:1254`; `evaluate` `:1264`; `UpdateRuleBody`
  `:1414`; `update_rule` `:1442`; `run_on_load` `:1816`.
  `routes/governance.rs`: `CreateQualityRuleBody` `:2274`;
  `create_quality_rule` `:2296`.
- `lakehouse-api/src/routes/quality_load.rs`: `pipeline_table` `:43`;
  `pipeline_loaded` `:99`.
- `lakehouse-api/src/routes/catalog_source.rs`: `ReadSource` `:44`;
  `clickhouse_source` `:111`.
- `lakehouse-api/src/routes/lineage.rs`: the authored pipeline edges in
  `add_tenant_owned` `:391` (`input_tables_of` `:466`).
  `routes/lineage/columns.rs`: `zone_key` `:53`.
- `lakehouse-api/src/policy/pipelines.rs:47`: the compile row.
- `lakehouse-api/src/audit_coverage.rs:302`: the compile row.
- `lakehouse-api/tests/route_auth/pipelines.rs:203`: compile asserted both
  ways. `tests/fixtures/route_policy_snapshot.txt`: the route snapshot.
- `lakehouse-api/src/routes/ai/registry.rs`: `draft_quality_rule_schema`
  `:1733`; `create_pipeline_schema` `:1813`. `routes/ai/tools/pipelines.rs`:
  `create_pipeline` `:473` (forwards to `create`). `routes/ai/tools/governance.rs`:
  `draft_quality_rule` `:411`.
- Tests: `lakehouse-api/tests/pipeline_compile_route.rs`,
  `pipeline_definition_save.rs`, `pipeline_lag_check.rs`, `quality_on_load.rs`,
  `column_lineage_pipeline.rs`; `lakehouse-store/tests/pipelines.rs`,
  `governance.rs`/`quality.rs`; `lakehouse-api/tests/fixtures/tool_schemas.json`.

Python, `dagster/dispar_orchestrate/`:

- `incremental_write.py`: `IncrementalConfig` `:80`; `MaterializationResult`
  `:112`; `_staging_name` `:324`; `_full_rebuild` `:343-410` (live create
  `:362-367`, F4); `_append` `:413-462`; `_partition_replace` `:473-537`;
  `write_incrementally` `:540-644`.
- `authored_factory.py`: `_canonical_clickhouse_zone` `:275`;
  `_is_safe_ch_identifier` `:319`; `_reading` `:352`; `_compiled_sql`
  `:424-470`; `_ensure_target_table`/`_write_clickhouse_table` `:473-583`
  (no product caller any more: the op writes through `write_incrementally`;
  the developer checks the tests that still call them and leaves them, or
  removes them with their tests in a commit that says why); `_op_for_pipeline`
  `:586-770` (compile `:718`, write `:729-749`, materialization `:757-763`,
  sync `:767`); `build_authored_lag_sensor` `:1455`; `_pipeline_target`
  `:1565`; `_pipeline_sources` `:1576`; the re-upload chain edges `:1706`,
  `:1714`; `build_authored_lag_sensors` `:1805` (`:1854`).
- `iceberg_sync.py`: `request_iceberg_sync` `:258`.
- `test_authored_factory.py`, `test_incremental_write.py`,
  `test_reupload_chain.py`.
- `ops/g7/g7_pipeline_test.py`: `_run_failure_message` `:486`;
  `_create_and_run_authored_pipeline` `:1290`; the BLD-16 case `:1342`;
  `main` `:1640`.

## 5. Migration

**`rust/migrations/0163_bld17_pipeline_publish_and_column_change.sql`.**

Why-header (in the file): BLD-17 P1–P12; existing rows get `replace` so they
run as before (P10, `BLD-1-AC9`); `published_tables` is derived from
`published` in one place in the store (as `input_tables` is); `blocks_publish`
defaults to false so no existing rule starts blocking.

```sql
ALTER TABLE pipeline_definition
    ADD COLUMN published JSONB NOT NULL DEFAULT '[]'::jsonb,
    ADD COLUMN published_tables TEXT[] NOT NULL DEFAULT '{}',
    ADD COLUMN on_column_change TEXT NOT NULL DEFAULT 'replace'
        CONSTRAINT pipeline_definition_on_column_change_check
        CHECK (on_column_change IN ('fail', 'add', 'replace'));
ALTER TABLE quality_rule
    ADD COLUMN blocks_publish BOOLEAN NOT NULL DEFAULT false;
```

No index: the tables are small and every reader is tenant- or id-scoped. The
BLD-20 guard reads `published_tables` under its advisory lock.

## 6. Tasks (S1)

One task per commit, in order. **Push after every commit.** Per commit, run
only the scoped checks named in the task (`AGENTS.md` "Keep build time
down"), plus `python3 ops/lint/check_bare_iceberg_count.py && python3 ops/lint/check_intra_package_imports.py`.
Never `cargo clean`. The planner opens the PR (ready for review) once the
first code commits are pushed so CI runs the whole suite and the gates.

If the code at any anchor is not what this plan says, **stop and report the
mismatch**; do not improvise a different design.

T1 to T8 are Rust and sit together (`lakehouse-store` then `lakehouse-api`,
the migration in the same sitting as its store code). T9 is Python, T10 the
gate.

- **S1-T1. Migration, store shape and the generalised claim (D1, D2, D3, P3).**
  - Section 5's migration.
  - `lakehouse-store/src/pipelines.rs`: new
    `pub struct PublishedStep { step: String, zone: String, table: String }`
    (`Serialize, Deserialize, Clone, Debug, PartialEq, Eq`, camelCase, every
    field `#[serde(default)]` — the compiler checks them and names the path)
    with `fn location(&self) -> String` like `PipelineInput::location`. New
    `pub enum OnColumnChange { Fail, Add, Replace }` with `as_str`/`parse`
    (`"fail"`, `"add"`, `"replace"`; anything else `None`).
  - `AuthoredDefinition` gains `published: Vec<PublishedStep>` and
    `on_column_change: String`; `PipelineDefinitionSnapshot` gains both with
    `#[serde(default)]` (an old snapshot has none, and its `on_column_change`
    default is `"replace"`: a `fn replace() -> String` serde default, not
    `""`).
  - `Pipeline`, `PipelineRow` and `RunnablePipeline`'s definition gain the
    fields; `Pipeline` gains `published_tables: Vec<String>` (wire
    `publishedTables`); add the columns to `PIPELINE_COLUMNS` and every
    `query_as` that lists them.
  - `DefinitionColumns` gains `published_tables`; `definition_columns` takes
    the published list as a third argument. Callers: create, update, restore.
  - `CreatePipelineInput` gains `published`, `on_column_change`;
    `UpdatePipelineInput` gains `published: Option<Vec<PublishedStep>>`,
    `on_column_change: Option<String>` (`None` keeps the stored value:
    `COALESCE($n, published)` in the `UPDATE`). `restore_pipeline` writes the
    snapshot's values.
  - **The claim (P3, rule 4).** Generalise `assert_output_table_unclaimed`
    into `assert_tables_unclaimed(tx, exclude_id, tables: &[(&str, &str)])`:
    every table the pipeline writes (output, then each published entry),
    normalised with `normalize_output_table`; take the advisory locks **in
    sorted key order** (two saves that claim the same two tables must not
    deadlock); refuse when any other pipeline has that key as its `target`
    **or** in its `published_tables` (the same `gold`→`serving` and
    `LOWER(TRIM())` folding on both). Same `output_table_conflict` 409 text.
    Create, update and restore call it once with the whole list; the old
    function goes (no second guard).
  - `governance.rs`: `QualityRule`, its row, `CreateQualityRuleInput` and
    `UpdateQualityRuleInput` (as `Option<bool>`, `None` keeps) gain
    `blocks_publish`; every select of `quality_rule` reads it.

  *Check:* `lakehouse-store/tests/pipelines.rs`:
  `a_published_step_and_the_column_choice_are_stored_and_read_back`,
  `published_tables_are_derived_from_the_published_list`,
  `an_update_without_published_keeps_the_stored_list`,
  `a_snapshot_written_before_0163_restores_no_published_step_and_replace`,
  `a_pipeline_made_before_0163_reads_replace_and_no_published_step` (insert a
  row with SQL omitting the new columns),
  `a_published_table_another_pipeline_writes_as_output_is_refused`,
  `an_output_another_pipeline_publishes_is_refused`,
  `a_legacy_gold_published_table_collides_with_a_serving_output`,
  `a_pipeline_updating_itself_keeps_its_own_published_tables`.
  The existing BLD-20 tests stay green unchanged. Governance:
  `a_rule_is_stored_with_blocks_publish_and_an_update_without_it_keeps_it`.
  `cargo fmt --check && cargo clippy -p lakehouse-store --all-targets -- -D warnings && cargo test -p lakehouse-store --test it pipelines:: governance:: quality::`.
  The API crate must still compile: fill the new struct fields at every
  `lakehouse-api` construction site with today's values — `cargo check -p lakehouse-api`.

- **S1-T2. The compiler checks the published list (P1, P3, D6).** In
  `pipeline_compile.rs`:
  - `pub const MAX_PUBLISHED: usize = 5;` and the D6 save sentences as
    constants.
  - New pure `pub fn check_published(inputs, steps, target: (&str, &str), published: &[PublishedStep]) -> Result<(), DefinitionError>`:
    the count; each `step` names a step exactly and is not the last; no two
    entries name the same step; each `table` passes `valid_name` (the rule
    `validate_target_table` applies); no entry equals the target or an input
    location (compared after the `gold`→`serving` folding the compiler
    already applies to `OUTPUT_IS_INPUT`); no two entries share a location.
    Paths `published`, `published[i].step`, `published[i].table`. The zone is
    checked by the route with `validate_target_zone` (rule 4: one zone rule).
  - New `pub fn compile_published(inputs, steps, published, catalog_db) -> Result<Vec<String>, DefinitionError>`:
    `compile(inputs, steps, Some(&entry.step), catalog_db)` for each, in
    order, the error path rewritten to `published[i]`.

  *Check:* unit tests in `pipeline_compile.rs`'s `mod tests`, one per rule
  (`a_published_entry_naming_the_last_step_is_refused_at_published_0_step`,
  `six_published_steps_are_refused`, `a_published_table_equal_to_an_input_is_refused`,
  `a_published_table_equal_to_the_output_in_its_gold_spelling_is_refused`,
  `two_entries_with_one_table_are_refused_at_the_second`,
  `two_entries_naming_one_step_are_refused_at_the_second`,
  `a_published_table_named_with_two_leading_underscores_is_refused`,
  `compile_published_stops_at_the_named_step` — the text ends with
  ``SELECT * FROM `paid` `` and holds no CTE after it).
  `cargo clippy -p lakehouse-api --all-targets -- -D warnings && cargo test -p lakehouse-api --lib pipeline_compile`.

- **S1-T3. Create, update, restore, generate take the new fields (D3, P3, P10).**
  - `CreatePipelineBody` gains `#[serde(default)] published: Vec<PublishedStep>`
    and `#[serde(default)] on_column_change: Option<String>`; absent → `"add"`.
    `UpdateBody` gains both as `Option`.
  - Parse `onColumnChange` with `OnColumnChange::parse`; anything else is a
    400 with D6's sentence.
  - Canonicalise each published zone the way the target's is (`gold` →
    `serving`) and refuse it with `validate_target_zone`; then
    `check_published` (400 naming the path); then put each published statement
    through the same save check as the output (`save_check_compiled`), giving
    it the path to name rather than writing a second check (rule 4). The
    store's claim (T1) answers the cross-pipeline 409.
  - Update with `published` absent keeps the stored list, and the stored list
    is still checked against the new steps: a step renamed or removed by a
    client that does not know `published` is refused at `published[i].step`,
    not left dangling.
  - Restore: the snapshot's values, checked the same way. Generate and draft →
    ready (`BLD-13`) reach the same check (they share create's path; confirm
    and name the function in the handoff).

  *Check:* `lakehouse-api/tests/pipeline_definition_save.rs`:
  `a_pipeline_is_created_with_a_published_step_and_reads_it_back`,
  `a_create_without_on_column_change_stores_add`,
  `an_update_without_the_new_fields_keeps_them`,
  `a_published_table_another_pipeline_writes_is_refused_with_409`,
  `a_published_table_equal_to_the_output_is_refused`,
  `a_gold_published_zone_is_stored_as_serving`,
  `a_bronze_published_zone_is_refused`,
  `renaming_a_published_step_without_sending_published_is_refused_at_published_0_step`,
  `a_published_step_reading_a_table_the_author_may_not_read_is_refused_at_save`,
  `an_unknown_on_column_change_is_a_400`.
  `cargo test -p lakehouse-api --test it pipeline_definition_save::`.

- **S1-T4. The compile answer carries the published statements (D4).** In
  `compile_pipeline`: after the output's rewrite, `compile_published` then
  `check_and_rewrite` each as the author, with the same refusal mapping; add
  `published` (`step`, `zone`, `table`, `sql`, `readsIceberg`) and
  `onColumnChange` to the `json!`. Do not note published statements for column
  lineage (P8).

  *Check:* `lakehouse-api/tests/pipeline_compile_route.rs`:
  `the_compile_answer_lists_each_published_step_rewritten_as_the_author` (a
  masked column of the author is masked in the published `sql`),
  `a_pipeline_with_no_published_step_answers_an_empty_list_and_its_choice`,
  `a_published_step_that_reads_no_bronze_input_says_reads_iceberg_false`,
  `a_published_step_that_no_longer_compiles_refuses_the_whole_compile_with_422`.
  `cargo test -p lakehouse-api --test it pipeline_compile_route::`.

- **S1-T5. The column comparison (P9, D6), pure.** New module
  `lakehouse-api/src/pipeline_publish.rs` (`pub mod pipeline_publish;` in
  `lib.rs` next to `pipeline_compile`):
  - `pub const STAGING_PREFIX: &str = "__staging_";` with a doc saying it
    mirrors `incremental_write._staging_name` and that a test on each side
    pins the text.
  - `pub struct ColumnChange { removed, added, retyped: Vec<String> }`;
    `pub fn column_change(live: &[(String, String)], new: &[(String, String)], mode: OnColumnChange) -> Option<ColumnChange>`:
    `None` when the run may publish. `live` empty (first run) → `None`.
    `Replace` → `None`. `Add` → `Some` only when something is removed or
    retyped. `Fail` → `Some` on any difference. Compare as sets by name; a
    type is compared as the exact `system.columns.type` string.
  - `not_published_columns`, `not_published_rule`, `not_published_unchecked`
    — D6's text, lists cut at 10 with `and N more`.

  *Check:* unit tests: `a_first_run_publishes_whatever_its_columns`,
  `take_the_new_columns_publishes_a_removed_column`,
  `allow_new_columns_publishes_an_added_column`,
  `allow_new_columns_stops_a_removed_column`,
  `allow_new_columns_stops_a_retyped_column`,
  `stop_the_run_stops_an_added_column`, `column_order_alone_is_not_a_change`,
  `the_sentence_lists_ten_names_and_counts_the_rest`,
  `the_staging_prefix_is_the_orchestrators`.
  `cargo test -p lakehouse-api --lib pipeline_publish`.

- **S1-T6. The quality gate (P11, P12, P13, P16).** In `routes/quality.rs`:
  - Split `evaluate` into `resolve` + `async fn evaluate_on(state, rule, source: &ReadSource, run_by) -> Result<Verdict, RunError>`
    (the column check, `check_sql`, `record_run`, the incident calls), so
    `evaluate` is `resolve` + `evaluate_on` and nothing else changes.
  - New `pub(crate) async fn check_before_publish(state, table_key: &str, staging: &ReadSource, run_by: &str) -> Result<Option<String>, PublishCheckError>`:
    the rules with `blocks_publish` whose `asset` (trimmed, lower-cased,
    `zone_key`-normalised) equals `table_key`; each through `evaluate_on` with
    `per_load` false; the first failed verdict returns
    `Some(not_published_rule(..))`; a rule the evaluator cannot run returns
    `Some(not_published_unchecked(..))`; a query failure is
    `PublishCheckError` (→ 503). Recorded with
    `run_by = "pipeline {name}, before publishing"`.
  - `create_quality_rule` and `update_rule` accept `blocksPublish`; refuse it
    (400, D6) when `parse_threshold` fails or the asset's zone is `bronze`.

  *Check:* new `lakehouse-api/tests/quality_publish_gate.rs` (a `mod` line in
  `tests/it.rs`, `use crate::common;`), or `quality_on_load.rs` where it
  already mocks `ClickHouse`:
  `a_failed_blocking_rule_returns_its_sentence_and_is_recorded_as_run_by_the_pipeline`,
  `a_warning_does_not_block`,
  `a_rule_without_blocks_publish_is_not_run_before_publishing`,
  `a_blocking_rule_whose_column_is_missing_from_the_new_rows_blocks`,
  `a_rule_on_another_table_is_not_run`,
  `marking_a_rule_with_an_unreadable_threshold_as_blocking_is_refused`,
  `marking_a_bronze_rule_as_blocking_is_refused`.

- **S1-T7. The publish check route (D5).** New file
  `routes/pipeline_publish.rs` (`mod` line in `routes/mod.rs`), handler
  `pub async fn publish_check(State, Extension<Principal>, Path<String>, body: Bytes) -> ApiResult<ApiJson<Value>>`:
  - the caller narrowing and the author resolution of `compile_pipeline`,
    moved into one `pub(crate)` helper both handlers call (rule 4);
  - body `{ runId, staged }` (D5); `runId` non-empty, else 400; `staged`
    equal as a set of `zone.table` (canonical zones) to the stored output +
    published locations, else 422 `STAGED_MISMATCH`; `mode` one of the three;
  - per table, output first: `clickhouse_source(.., zone, STAGING_PREFIX + table)`
    (`None` → `publish:false`, `STAGING_MISSING`) and
    `clickhouse_source(.., zone, table)` (`None` → first run);
    `column_change` with the stored choice → the sentence; then, unless P16
    skips it (`mode` is `append`/`partition_replace` and `rows` is 0),
    `check_before_publish`;
  - a `ChError` → `upstream_error` (503); never `?` on it into the response.
  - Route registered beside compile in `authored_pipelines_routes.rs`;
    `POLICY_TABLE` row after the compile row (`policy/pipelines.rs:47`), same
    `pipeline:read` floor and reason; `audit_coverage.rs`:
    `Coverage::Excluded` with a new reason `EX_PUBLISH_CHECK` ("the
    orchestrator's check before a swap; it changes no definition, and each
    verdict is kept in the rule's run history"); regenerate
    `route_policy_snapshot.txt` the way its test says.
  - `tests/route_auth/pipelines.rs`:
    `the_publish_check_route_authorization_is_asserted_both_ways`, modelled on
    `:203`.

  *Check:* new `lakehouse-api/tests/pipeline_publish_check.rs` (`mod` line in
  `tests/it.rs`), `ClickHouse` mocked with `wiremock` as the quality tests do:
  `a_matching_staging_table_with_no_blocking_rule_is_published`,
  `stop_the_run_refuses_an_added_column_with_its_sentence`,
  `a_published_tables_column_change_is_reported_with_its_own_name`,
  `a_failed_blocking_rule_on_the_output_refuses_the_publish`,
  `an_empty_append_batch_checks_no_rule_on_the_output`,
  `a_staged_list_missing_a_published_table_is_refused_with_422`,
  `a_missing_staging_table_refuses_the_publish`,
  `a_clickhouse_failure_is_a_503_without_the_engines_text`,
  `a_user_with_pipeline_read_who_is_not_an_admin_is_refused_with_403`.
  `cargo test -p lakehouse-api --test it pipeline_publish_check:: route_auth:: sec11_guard`.

- **S1-T8. A published table is an output (P8) and the assistant (P15).**
  - Store: `lag_reader_predicate`: a reader also matches when the candidate's
    `published_tables && p.input_tables`; `upstream_downstream_pipelines_conn`:
    `(target = ANY($2) OR published_tables && $2 OR id = ANY($3))`;
    `find_target_lag_cycle_conn`: read `published_tables` with `target`, match
    an upstream when any of its outputs is an input. `targets_for_conn`:
    decide and say in the handoff whether its callers mean "the output" or
    "every table written"; change only the latter.
  - `routes/lineage.rs` `add_tenant_owned`: after the target's node and
    edges, the same for each `published_tables` entry (`zone_node`, one edge
    per input, label `authored pipeline {name} ({id}), step published`).
  - `routes/quality_load.rs` `pipeline_loaded`: the target's key and each
    published table's key (`pipeline_table`), so `on_load` rules of a
    published table run after a successful run.
  - Assistant: `create_pipeline_schema` gains `published` (array, `maxItems`
    5, items `step`, `zone` enum `["silver","serving"]` — the spelling
    `BLD-19` made the schema use — `table`, all required) and `onColumnChange`
    (enum `fail`, `add`, `replace`), and one sentence in the description: "To
    let other pipelines read an intermediate step, list it under published with
    its own table; onColumnChange says what a run does when the columns change
    (default add: new columns are fine, a removed or retyped column stops the
    run)." `draft_quality_rule_schema` gains `blocksPublish` (boolean, "stop
    pipelines from publishing this table when the check fails") and
    `tools/governance.rs` forwards it. Regenerate `tests/fixtures/tool_schemas.json`
    the way the snapshot test's doc says (never hand-edit it).

  *Check:* store tests
  `a_downstream_lag_pipeline_reading_a_published_table_is_found_as_downstream`,
  `a_pipeline_whose_published_table_is_read_has_a_reader`,
  `a_cycle_through_a_published_table_is_found`; API
  `the_lineage_graph_draws_a_published_table_from_every_input`,
  `an_on_load_rule_on_a_published_table_runs_after_the_run`,
  `create_pipeline_accepts_a_published_step_and_the_column_choice`,
  `draft_quality_rule_forwards_blocks_publish`,
  `tool_schemas_snapshot_is_byte_identical` with the new fixture.

- **S1-T9. The orchestrator stages everything, checks once, then commits (P6, P13, P14, P16–P18, F4).**
  - `incremental_write.py`: split each strategy into **prepare** and
    **commit**. New frozen dataclass `PreparedWrite` (zone, table, staging
    name, `mode` — `full`/`append`/`partition_replace` after the fallbacks —,
    `full_reason`, the staged row count, the before-count/watermark the result
    needs, and what commit must run). `prepare_write(target, zone, table, sql, reads_iceberg, config) -> PreparedWrite`
    runs every decision and statement `write_incrementally` runs today up to
    and including the staging `INSERT` (and, for `partition_replace`, the
    `system.parts` read); `commit_write(target, prepared) -> MaterializationResult`
    runs the statement that makes rows live (full: `CREATE DATABASE IF NOT
    EXISTS` + the live `CREATE TABLE IF NOT EXISTS … LIMIT 0` **moved here
    from before the staging (F4)** + `EXCHANGE`; append: the
    `INSERT … SELECT * FROM staging` when the batch is not empty; partition
    replace: the `REPLACE PARTITION`s), the after-counts, and drops staging;
    `abort_write(target, prepared)` drops staging. `write_incrementally`
    stays, as `prepare_write` then `commit_write` (with `abort_write` on an
    exception), so its existing tests and every other caller keep passing
    unchanged — any test that must change says why in the commit (rule 2:
    the live table's create moved on purpose, F4). The module docstring gains
    the two-phase paragraph and P6's limit.
  - `authored_factory.py`: `_compiled_sql` returns a frozen dataclass
    `CompiledRun(sql, reads_iceberg, published: tuple[PublishedSql, ...], on_column_change)`.
    `published` absent → empty (an API older than this change); a
    `published` that is not a list of `{step, zone, table, sql, readsIceberg}`,
    or a zone/table that fails `_is_safe_ch_identifier` or is `bronze` →
    `AuthoredEnforceRefused` (not retried). Zones go through
    `_canonical_clickhouse_zone`.
  - New `_publish_check(cfg, pipeline_id, run_id, prepared: list[PreparedWrite]) -> str | None`
    (the reason, or `None` to publish): `requests.post(..., timeout=60)`;
    404/409/422 → `AuthoredEnforceRefused`; any other non-2xx
    `raise_for_status()` (retried); a body that is not
    `{"publish": bool, "reason"?: str}` → `AuthoredEnforceRefused(_ENFORCE_BAD_BODY)`.
  - The op: prepare the output with its `IncrementalConfig`, then each
    published table as a full rebuild (`IncrementalConfig` with `kind="batch"`,
    P17); `_publish_check`; on a reason, `abort_write` every prepared table
    and raise `Failure(description=f"authored pipeline {id!r} not published: {reason}", allow_retries=False)`
    (P14); on an exception at any point before the commits, `abort_write`
    what was prepared and re-raise as today (retryable stays retryable). Else
    `commit_write` each, output first; one `AssetMaterialization` per table
    (`{zone}.{table}`, its metadata); `request_iceberg_sync(zone, table, log)`
    after each commit (P17). The op returns the output's `rows` as today.
  - `_pipeline_outputs(p) -> list[str]` (the target, then each
    `definition.published` location, canonical zones) beside
    `_pipeline_target`; the lag sensors (`:1854`) and the re-upload chain
    (`:1706`, `:1714`) match through it (P8, `BLD-14`).

  *Check:* `test_incremental_write.py`:
  `test_prepare_then_commit_equals_the_one_call_write_for_each_strategy`,
  `test_abort_drops_staging_and_leaves_the_live_table_untouched`,
  `test_the_first_full_run_creates_the_live_table_only_at_commit`,
  `test_the_staging_prefix_is_the_apis`.
  `test_authored_factory.py`, each name a sentence:
  `test_a_published_step_is_staged_checked_and_committed_after_the_output`,
  `test_a_refused_check_commits_nothing_and_drops_every_staging_table`,
  `test_a_refused_check_fails_without_retry_and_says_why`,
  `test_a_check_the_api_cannot_answer_is_left_retryable`,
  `test_the_check_is_sent_the_mode_and_rows_of_each_staged_table`,
  `test_an_incremental_output_with_a_published_step_appends_the_output_and_rebuilds_the_step`,
  `test_each_committed_table_asks_for_its_iceberg_sync_and_a_refused_run_asks_for_none`,
  `test_a_published_entry_with_an_unsafe_name_is_refused_before_any_sql`,
  `test_an_api_without_published_writes_only_the_output`.
  `test_reupload_chain.py` / lag sensor tests:
  `test_a_downstream_pipeline_reading_a_published_table_follows_it_in_the_reupload_chain`,
  `test_a_downstream_lag_pipeline_follows_a_published_table`.
  No network: HTTP is patched as the existing compile tests patch it.
  `(cd dagster && python -m pytest dispar_orchestrate/test_incremental_write.py dispar_orchestrate/test_authored_factory.py dispar_orchestrate/test_reupload_chain.py -q)`,
  then the two repo lints.

- **S1-T10. Gate case (needs the real stack).** In `ops/g7/g7_pipeline_test.py`,
  a new `step_a_published_step_feeds_another_pipeline_and_the_checks_hold_the_table()`
  after the BLD-16 case, called from `main`, using
  `_create_and_run_authored_pipeline`:
  1. Pipeline A: the Bronze orders input, step `paid` (a filter form step),
     step `by_country` (an aggregate); `published` = `paid` →
     `silver.g7_bld17_paid`; output `silver.g7_bld17_by_country`;
     `onColumnChange: "fail"`. Run it. Both tables' row counts equal the same
     `SELECT` run directly (`ch_query`).
  2. Pipeline B: input `silver.g7_bld17_paid`, no step, output
     `silver.g7_bld17_paid_copy`. Run it; same count.
  3. Change A's last step to drop one measure; run. The run fails; its failure
     message (`_run_failure_message`) contains `columns changed (removed:`;
     `system.columns` of `silver.g7_bld17_by_country` is unchanged;
     `silver.g7_bld17_paid` is unchanged too (P6).
  4. Put the step back; add a blocking rule `rows >= 100000000` on
     `silver.g7_bld17_by_country`; run. Fails with `quality rule`; the rule's
     runs hold a failed run by `pipeline …, before publishing`.
  5. Delete the rule and both pipelines; drop the three tables (also on
     failure, in a `finally`).

  *Check:* `python3 -m py_compile ops/g7/g7_pipeline_test.py` locally; the
  case runs in CI's `g7` job on the PR. Quote that job's result in the
  handoff, or write *not verified* with the reason.

## 7. Tasks (S2, console; on `feat/bld-1-console-finish`)

No cargo. Per commit: `bun run typecheck` and the touched tests; `bun run lint`
on the last commit. Codes against D2/D4; merged after S1.

- **S2-T1. Contracts and clients.** `services/contracts/pipelines.ts`:
  `type PublishedStep = { step: string; zone: string; table: string }`;
  `type OnColumnChange = "fail" | "add" | "replace" | string`;
  `AuthoredDefinition` gains `published?: PublishedStep[]`,
  `onColumnChange?: OnColumnChange` (optional: an API before S1 sends
  neither); `Pipeline` gains `publishedTables?: string[]`; create and update
  bodies gain both (optional). `services/contracts/governance.ts`:
  `QualityRule`, `CreateQualityRuleInput`, `UpdateQualityRuleInput` gain
  `blocksPublish` (optional). A client test per contract change.
- **S2-T2. Editor state (P1–P3, P7).** `lib/pipeline-editor.ts`: `EditorState`
  gains `published: { stepId: string; zone: string; table: string }[]` (keyed
  by step id so a rename follows, as `StepRead` does) and `editorStateFrom`
  maps stored `step` names to ids; `removeItem` drops the entry; `moveStep`
  that makes a published step last is a problem, not a silent drop;
  `editorProblems` adds P1/P3's rules (the API's sentences where they are the
  same rule); `definitionBody` emits `published` with names;
  `definitionChanged` sees both new fields; new
  `suggestPublishedName(outputTable, stepName)` (P2, cut to 48).
- **S2-T3. The publish section on a step.** Every step pane except the last
  (under `StepHeader`, `pipeline-editor-panes.tsx:320`): a switch "Publish this
  step as a table", then the zone (the output's zone list) and the table name;
  when turned off or the step is removed, the note "The table stays as it is
  and stops being refreshed." (P7). `pipeline-editor.tsx` keeps `published` in
  state and in the save bodies (`:384-413`).
- **S2-T4. The Output pane (P9, P10, P11, P13, P16).** `OutputPane`
  (`:1507`): "When the columns change": three radio options — **Stop the
  run** ("any added, removed or retyped column stops the run; the table keeps
  its last version"), **Allow new columns** ("new columns are added; a removed
  or retyped column stops the run"), **Take the new columns** ("the table
  takes whatever the last step returns; a dashboard that reads a removed column
  breaks"). A new pipeline starts on Allow new columns; an existing one shows
  its stored choice. Below: "Checked before publishing" — the rules with
  `blocksPublish` whose asset is the output or a published table (through
  `useService`), each with its threshold, or "No rule stops this pipeline
  from publishing." and a link to `/governance/data-quality/rules/new`. Under
  Incremental (`BLD-12`) one more line: "An incremental run checks only the
  rows it adds or replaces."
- **S2-T5. The switch on a rule.** `quality-rule-create-page.tsx` and
  `quality-rule-edit-dialog.tsx`: a switch "Stop pipelines from publishing
  this table when this check fails" (off by default), sent as
  `blocksPublish`; the API's refusal shown as the form's error.
  `data-quality-columns.tsx`: a "Blocks publishing" badge.
- **S2-T6. Read view and flow.** `pipeline-definition.tsx` (Output table panel
  `:432`): the published tables and the column choice.
  `pipeline-flow-layout.ts` (`authoredFlow`, target node `:258-269`): one
  extra output node per published table, with an edge from its step.

  *Checks (S2):* `lib/pipeline-editor.test.ts` (a rename keeps the entry;
  removing the step drops it; moving it last is a problem; the body has names;
  the suggested name is cut to 48); the panes' tests (turning publish on
  proposes P2's name; the save body carries the entry; the last step shows no
  section; each column-change option is sent; the blocking list shows only
  blocking rules of these tables); the rule create/edit tests send and keep
  `blocksPublish`; `pipeline-flow-layout.test.ts` (a published step draws a
  second output node); the read view shows both tables.

## 8. Verification for the handoff (the full block)

Run once per slice, before its handoff, for the languages it touched:

```bash
cd rust && cargo fmt --check && cargo clippy --workspace --all-targets --all-features -- -D warnings && cargo test --workspace
bun run typecheck && bun run lint && bun run test
python3 ops/lint/check_intra_package_imports.py && python3 ops/lint/check_bare_iceberg_count.py
(cd dagster && python -m pytest dispar_orchestrate -q)
git status
```

S1 runs the Rust and Python lines; S2 the `bun` line. Per the owner's rule of
2026-10-30, CI's cargo run on the PR stands in for the full local
`cargo test --workspace`: the developer runs each task's scoped commands
locally and quotes CI for the rest, with counts. No compose change, so no
`docker compose up`. The `g7` case runs in CI; quote its job or write *not
verified*.

Tests that fail on `main` (the reviewer checks each fails before its task):
the S1-T1 round trips and the generalised claim; every
`check_published`/`compile_published`/`pipeline_publish` unit test; the save,
compile and publish-check route tests; the two-way auth test; the quality gate
tests; the lag, lineage and re-upload tests; the fixture snapshot; the new
writer and factory tests; S2's tests.

## 9. Before S1 starts (planner)

1. P1 to P18 go on the feature page as decisions 28 to 45 (after part 2's
   19 to 27), marked planner defaults under the owner's authorisation of
   2026-11-29; acceptance rows `BLD-1-AC22` to `BLD-1-AC30`; capability 15's
   limit ("A dashboard that reads a column … breaks") says it holds only
   under Take the new columns. Done in the closeout commit of the console
   slice (the feature page is one file, written once).
2. Hand S1 to the developer.

## 10. Out of scope

- Reading a published table back inside the same run instead of computing
  the step twice (P5); incremental refresh of a published table (P17).
- Column lineage for a published table (follow-up to `DATA-57`).
- Dropping a published table when it is turned off or its pipeline is
  deleted (P7).
- Blocking rules for ingestion loads (connectors, uploads): only pipeline
  runs consult `blocks_publish`.
- Any change to `run_finished_event`, `pipeline_lag.rs`, the alerts, the BI
  builder, Query Studio, or the form steps' grammar.
- Python steps (`DEC-1`), dbt (`DEC-2`).

## Handoff

### S1 — feat/bld-17-publish-api

Base `origin/main` `dc11cb958`, plan commit `b38f020b7`. Migration `0163`
was free (`ls rust/migrations` checked before the first commit). One task
per commit, each pushed.

Commits (oldest first):

- `d20cadd12` feat(store): BLD-17 S1-T1 store the published steps and the column choice
- `8b350ea64` feat(pipelines): BLD-17 S1-T2 check and compile the published steps
- `e625d2fe6` feat(pipelines): BLD-17 S1-T3 take published and onColumnChange on save
- `9f22eda3c` feat(pipelines): BLD-17 S1-T4 compile each published step for the author
- `b5fefcbf1` feat(pipelines): BLD-17 S1-T5 compare columns and write the refusal text
- `403274f36` feat(quality): BLD-17 S1-T6 gate a publish on the blocking rules
- `69a230adf` feat(pipelines): BLD-17 S1-T7 check a publish before the swap
- `e39868193` feat(pipelines): BLD-17 S1-T8 published tables are outputs, and the assistant
- `31962e5db` feat(orchestrator): BLD-17 S1-T9 stage everything, check, then commit
- `639923a2e` test(g7): BLD-17 S1-T10 a published step feeds a pipeline; checks hold

Commands run, with counts (all foreground, `CARGO_TARGET_DIR=/home/rismana/rantai/cargo-target-1`; the
Python tests ran in a throwaway venv `/home/rismana/rantai/bld17-venv` built with
`pip install -e dagster` + `pytest`, because this worktree has no project venv):

- `cargo fmt --check` — clean on every commit.
- `cargo clippy -p lakehouse-store --all-targets -- -D warnings` — clean.
- `cargo clippy -p lakehouse-api --all-targets -- -D warnings` — clean.
- `cargo clippy --workspace --all-targets --all-features -- -D warnings` — clean
  (before the handoff; this is the section 8 Rust line minus `cargo test --workspace`).
- `cargo nextest run -p lakehouse-store --test it -E 'test(/^(pipelines|governance|quality)::/)'`
  — 132 passed at S1-T1 (including the 10 new store tests), 135 passed after S1-T8
  (the three new lag/cycle tests).
- `cargo test -p lakehouse-api --lib pipeline_compile` — 68 passed.
- `cargo test -p lakehouse-api --test it pipeline_definition_save::` — 30 passed.
- `cargo test -p lakehouse-api --test it pipeline_compile_route::` — 30 passed.
- `cargo test -p lakehouse-api --lib pipeline_publish` — 9 passed.
- `cargo test -p lakehouse-api --lib publish_gate` — 7 passed.
- `cargo test -p lakehouse-api --test it quality_publish_gate::` — 2 passed.
- `cargo test -p lakehouse-api --test it pipeline_publish_check::` — 9 passed.
- `cargo test -p lakehouse-api --test it route_auth::` — 114 passed (with the new
  two-way publish-check assertion); `sec11_guard` — 4 passed.
- `UPDATE_ROUTE_POLICY_SNAPSHOT=1 cargo test ... route_auth::route_policy_snapshot_matches_fixture`
  then the plain test — regenerated `tests/fixtures/route_policy_snapshot.txt` (+2 lines).
- `cargo test -p lakehouse-api --lib write_tool_schema_fixture -- --ignored` then
  `tool_schemas_snapshot_is_byte_identical` — regenerated `tests/fixtures/tool_schemas.json`
  and byte-identical after.
- `(cd dagster && python -m pytest dispar_orchestrate/test_incremental_write.py
  dispar_orchestrate/test_authored_factory.py dispar_orchestrate/test_reupload_chain.py -q)`
  — 188 passed, 9 subtests.
- `(cd dagster && python -m pytest dispar_orchestrate -q)` — 2884 passed, 1 skipped,
  301 warnings, 2 failed: `test_adapters_oracle.py::test_a_tls_dial_really_encrypts_and_checks_the_certificate_dn`
  (`assert ['refused'] == ['ok']` — the local TLS listener is refused in this
  environment) and `test_parquet_ingest.py::test_floats_are_written_in_the_shortest_form_that_reads_back`
  (`OverflowError: float too large to pack with f format`, an arrow/numpy version in
  this ad-hoc venv). Neither file touches S1; **not verified** as pre-existing on
  `main` — CI's pinned environment is the authority.
- `python3 ops/lint/check_bare_iceberg_count.py && python3 ops/lint/check_intra_package_imports.py`
  — both OK on every commit.

Not run here / not verified:

- `cargo test --workspace` and CI's six nextest partitions: CI runs them on the PR
  (the owner's rule of 2026-10-30 stands in).
- The `g7` case: this worktree has no stack, so only
  `python3 -m py_compile ops/g7/g7_pipeline_test.py` ran. **Not verified**; it runs
  in CI's `g7` job on the PR.
- `docker compose config` / `up`: no compose change in S1.

Deviations and notes for the reviewer (none changes a P or D decision):

1. **S1-T6 test placement.** `check_before_publish`/`PublishCheckError` are
   `pub(crate)` as the plan says, and `ReadSource` is `pub(crate)` too, so an
   integration test cannot build the gate's input. Its five behavioural tests are
   therefore `#[sqlx::test]` unit tests in `routes/quality.rs`'s
   `mod tests::publish_gate` (real Postgres + wiremock `ClickHouse`), and
   `tests/quality_publish_gate.rs` holds the two route refusals. S1-T6 carried a
   temporary `#[allow(dead_code, reason = ...)]` on the gate (its only product
   caller is S1-T7's handler); it was removed in `69a230adf`.
2. **S1-T3 shared seams, for the handoff record.** `check_published_definition`
   (zones + `check_published` + each published statement's `save_check_compiled`
   with path `published[i]`, then the output's own `compile_and_save_check`),
   `check_new_pipeline_definition` (create and `generate`) and
   `check_edited_definition` (update; the effective list is the body's or the
   stored one). `set_status_route`'s `draft -> ready` calls
   `check_published_definition` + `parse_on_column_change` too. `generate` and
   `draft -> ready` therefore share `create`'s path: `check_new_pipeline_definition`
   and `compile_and_save_check`.
3. **S1-T4 message for a stale entry.** `compile_published` re-paths the
   compiler's own inner refusal, so a stored entry naming a missing step answers
   `published[0]: upTo must name an input or a step of this pipeline` (not
   `check_published`'s sentence) — the plan's "the error path rewritten to
   `published[i]`" taken literally; the compile route never runs `check_published`.
4. **S1-T8 `targets_for_conn` is unchanged**, as asked: both callers
   (`upstream_downstream_pipelines_conn` and `pipeline_lag`'s input list) use it
   for a `depends_on` edge, which asks for the upstream pipeline's declared
   OUTPUT to have succeeded, not for every table it writes.
5. **S1-T8 assistant forwarding.** `tools/governance.rs` already passes the whole
   tool-args map to the console's `create_quality_rule`, so `blocksPublish` is
   forwarded with no code change; the test pins it end to end.
6. **S1-T2 extra.** `cargo clippy -p lakehouse-api --all-targets` compiles the
   crate's test code, so that commit also filled the test-side construction sites
   of S1-T1's new fields (today's values); the change is in `8b350ea64` with a note.
7. **S1-T9 test changes.** The writer now reads the staged row count (the publish
   check sends it), so the count iterators in `test_authored_factory.py` gained a
   third answer; `_compiled_sql`'s answer is a dataclass; and the live table's
   `CREATE` moved into the commit on purpose (F4). Reasons are at each test site.
8. **S1-T5 name-list review.** `column_change` sorts every list; `not_published_columns`
   emits `removed`, `added`, `type changed` in that order, each cut at ten with
   `and N more`.

## Review

### S2 — feat/bld-1-console-finish

Developer: Opus developer session (console UI, `AGENTS.md` 2026-11-04).
Branch `feat/bld-1-console-finish` off `b38f020b7` (`origin/main`
`dc11cb958` plus the plan commit). Console only: no `rust/`, `dagster/`,
`ops/` or `docs/core/` file changed. Built against D2, D4 and D6 as
written; S1 is not merged, so nothing was run against a real API.

Commits, one task each:

- `1c6cbadd7` S2-T1 contracts for published steps, the column choice and blocking rules
- `b8e391fb3` S2-T2 the editor state holds the published steps
- `2d7621f0e` S2-T3 publish a step from its pane
- `5434cd812` S2-T4 the column choice and the rules checked before publishing
- `1d34acdc6` S2-T5 the switch that makes a rule stop a pipeline from publishing
- `91414cd7f` S2-T6 the read view and the flow show the published tables

The text slice's commits follow on the same branch (see the text plan's
handoff).

Commands run, in the foreground, on the head commit before this entry
(local `bun` is 1.4.2; the repo pins `bun@1.3.12`):

- `bun run typecheck`: clean.
- `bun run lint`: 0 errors, 13 warnings. None is in a file this branch
  touches (they are in `data-table.tsx`, `sidebar.tsx`, `sso-page.tsx`,
  `alerts-page.tsx`, `login-page.tsx`, `connector-ingest-panel.test.tsx`,
  `use-copilot.ts`, `pipeline-detail-page.tsx`, `use-data-table.ts`,
  `dashboard-specs.ts`, `uploads.test.ts`, `http.ts`).
- `bun run test`: 5,611 pass, 1 skip, 1 fail, 5,613 tests across 500
  files. The one failure is
  `src/features/queries/query-studio-download.test.tsx` > "the elapsed time
  of a run > ticks every second while the run is in flight"
  (`ReferenceError: jest is not defined` inside `@testing-library/dom`'s
  `waitFor` under fake timers). It fails the same way on `origin/main`
  `dc11cb958`: I ran that file alone in a detached worktree of `dc11cb958`
  (7 pass, 1 fail). This branch touches nothing under `src/features/queries`.
  It looks like a local `bun` 1.4.2 against 1.3.12 difference; CI is the
  judge. *Not verified on CI.*
- `python3 ops/lint/check_bare_iceberg_count.py`: OK.
  `python3 ops/lint/check_intra_package_imports.py`: OK.
- `git status`: clean, nothing generated staged.

Scoped checks per commit: `bun run typecheck` plus `bun test <the touched
test files>` on every commit; `bun run lint` (or `bun --bun eslint` on the
touched files) on S2-T6 and on text T2.

**Mismatch with the plan, reported, not improvised (S2-T2).** The plan says
"`definitionChanged` sees both new fields". `definitionChanged` decides only
D17a's sentence ("This pipeline will read as you from now on."), and the API
moves the reader only when `inputs` or `steps` change
(`routes/authored_pipelines.rs` `update`, `inputs_changed =
stored.inputs != form.inputs || stored.steps != form.steps`, read at
`dc11cb958`); S1-T3 does not change that. Counting `published` or
`onColumnChange` would make the page say the save moves the reader when it
does not (principle 2). So `definitionChanged` is unchanged, its doc says
why, and a test pins it
(`a change to the published steps alone does not move the reader`). If S1
does move the reader on a change to `published`, this is a one-line change;
the planner decides.

Choices made inside the plan's decisions, for the reviewer to check:

- S2-T3: the last step shows no publish section, except while it is still
  published (a published step moved last), so the switch that turns it off
  stands next to P1's problem. Past five, the switch is shown disabled with
  "At most 5 steps of a pipeline can be published." Every save sends the
  list the page shows (an update always carries `published`). P7's note is
  on the step's pane when a stored one is turned off, and the Output pane
  lists every stored table a save stops refreshing (`droppedPublished`),
  because a removed step has no pane.
- S2-T3: a refusal that names `published[i]` is shown at the page level
  (the form's error), not on the step's pane: `errorTarget` reads
  `inputs[i]`/`steps[i]` only. Not in the plan; a follow-up if wanted.
- S2-T4: an existing pipeline for which the API reports no
  `onColumnChange` (an API before S1) opens on Take the new columns
  (`replace`, how such a pipeline runs, P10), and every save sends the
  choice. The rules list is `GET /api/governance/quality` through
  `useService`; when it is refused or fails, the pane says the rules could
  not be read rather than "none". Matching follows S1-T6 (trimmed,
  lower-cased, `gold.` as `serving.`).
- S2-T5: the add page sends `blocksPublish` only when on. The edit dialog
  sends it only when it changed, and shows the switch only when the caller
  knows the stored value: the catalog asset page's checks do not carry it,
  and a default `false` there would turn a stored `true` off.

*Not verified:*

- In a browser: *not verified in a browser* (no page was opened in any
  theme). Everything above is proved by the component tests with a stubbed
  `fetch`.
- Against S1: the wire shapes are D2/D4/D6 as written; S1 is not merged.
  The API's refusal sentences (D6) are shown as the form's error through the
  existing `apiFetch` mapping; their exact text was not seen from a real
  API.

## Review

### S1, round 1 — planner review, 2026-11-29, at `550b43da1` (PR #764)

Reviewed all ten tasks (`d20cadd12`..`639923a2e`): one-pipeline-per-table guard covers published tables with fixed lock order and `gold` -> `serving` folding; publish-check route compares staged tables to the stored definition, never leaks engine error text, and skips rule checks on an empty incremental batch; quality gate runs only blocking rules and fails closed when a rule cannot be checked; orchestrator stages every table, checks once, commits output first, and makes nothing live on refusal (no empty live table on first-run refusal); Iceberg sync requested once per published table; assistant schema updated with `published`, `onColumnChange`, and `blocksPublish` and `tool_schemas.json` regenerated; no `unwrap`/`expect` outside tests.

No `BLOCKER`, no `SHOULD-FIX`. One CI fix landed on PR #764 (`4ac7d225c`): `authored_factory.py` logs refusal reasons via `context.log.error` before raising `Failure` so `GET /api/pipelines/{id}/runs/{runId}/logs` and `g7` display the refusal sentence instead of only `Execution of step "..." failed.`. PR #764 merged 2026-11-29 after 51/51 CI checks (including `G3a`/`g7`) passed.

### S2, round 1 — planner review, 2026-11-29, at `3210b923c`

Verification as in the text plan's round 1 (same branch, same run). Read
against section 7 and D2/D6: contracts optional on the wire (an API before S1
sends neither field); published entries keyed by step id, so a rename follows
and a removal drops the entry; moving a published step last is a problem, not
a silent drop; every save sends the published list and the column choice the
page shows; the blocking-rules list reads `listQuality` once and says so when
it cannot read it; the rule switch is shown in the edit dialog only when the
stored value is known, so a default of off never erases a stored on.

No `BLOCKER`, no `SHOULD-FIX`. Accepted deviation from S2-T2's wording:
`definitionChanged` does not count `published` or `onColumnChange`, because it
only decides the "will read as you" sentence and S1's update moves who the
pipeline reads as only when its inputs or steps change (a published step reads
nothing the steps do not). If S1's review finds the API moving it on a
`published` change, this changes with it.


