# BI-86: the BI table bootstrap fails on a fresh ClickHouse

Backlog: `BI-86` (P0). Base: `main` at `91715b03a`. Developer: a non-Opus
agent. Planner and reviewer: Claude Opus.

## What happens

On an install whose ClickHouse has never held the console tables, every
Dashboards request answers 500 and keeps doing so after a restart. Found on
a fresh private dev stack on 2026-12-18. The log shows:

```
Code: 60. DB::Exception: Could not find table: bi_folder. (UNKNOWN_TABLE)
```

`console` then holds only `alert_rule`, `bi_board`, `bi_chart`,
`chat_session`, `gold_export_run`, `quality_run` and
`table_schema_version`. Every BI table after `bi_folder` is missing, and so
are the `bi_board` columns added after `tenant_id`.

Staging does not show it because its database predates the change. Any new
customer install, and any staging volume reset, does.

## Cause (verified at `91715b03a`)

- `ensure_bi_table_uncached` (`rust/crates/lakehouse-bi/src/store.rs:1026`)
  calls `ensure_tenant_columns(ch).await?` at `:1102`.
- `ensure_tenant_columns` (`:1167`) runs `ALTER TABLE console.{table} ADD
  COLUMN IF NOT EXISTS tenant_id …` for `bi_board`, `bi_chart` and
  `bi_folder`.
- `CREATE TABLE IF NOT EXISTS console.bi_folder` is at `:1127`, after that
  call. On a fresh database the third ALTER fails, the function returns early
  and everything after it is skipped.
- The failure is not cached (`ensure_bi_table`, `:739`), so every request
  retries and fails the same way.
- Introduced by `SEC-96` (#838).
- The existing test `ensure_bi_table_runs_ddl_at_most_once_per_process`
  (`:6149`) counts requests against a mock, so it cannot see order.

## Decisions

- Fix the order; do not add an "if table exists" guard around the ALTER.
  Every ALTER in the bootstrap runs after the CREATE of the table it changes.
- Prove it against a real, empty ClickHouse, not a mock: the order bug is
  invisible to a request-counting mock.

## Tasks

1. **Order.** Move `ensure_tenant_columns(ch).await?` to directly after the
   `CREATE TABLE IF NOT EXISTS console.bi_folder` statement, before anything
   after it that could rely on `tenant_id`. Then audit every other `ALTER` that
   `ensure_bi_table_uncached` reaches, including those in its helpers
   (`ensure_board_state_columns`, `ensure_field_tables`,
   `ensure_organise_tables`, `copy_legacy_embed_state` and the rest). List
   each one with the line of the CREATE it depends on in the handoff, and
   fix any other that runs before its table exists. Add a one-line comment
   at the call site saying why it sits there (`BI-86`).
   *Check:* `cargo clippy -p lakehouse-bi --all-targets -- -D warnings`.
2. **Test on a real empty ClickHouse.** Add `lakehouse-test-support` as a
   dev-dependency of `lakehouse-bi`; check there is no dependency cycle. In
   `store.rs`'s test module, write a test named as a full sentence:
   - start the shared container with `lakehouse_test_support::clickhouse::start()`;
   - run `ensure_bi_table_uncached` on the empty server;
   - assert that `SHOW TABLES FROM console` holds every table the bootstrap
     creates, listed in the test, and that `bi_folder`, `bi_board` and
     `bi_chart` have `tenant_id`;
   - run it a second time and assert it succeeds (idempotent).

   *Check:* the test fails on `91715b03a` with `UNKNOWN_TABLE` and passes
   after task 1. Quote both runs in the handoff.
   *Check:* `cargo test -p lakehouse-bi`.

## PR

One PR, two commits in task order. CI runs the full workspace. The reviewer
also proves it on the private dev stack: switch it to the branch and check
that `GET /api/dashboard/boards` answers 200 and the missing tables exist.

## Out of scope

- An init container or migration framework for ClickHouse console tables.
- Tenant attribution of rows written before `0169` (`SEC-103`).

## Handoff

(developer appends here)

## Review

(planner appends here)
