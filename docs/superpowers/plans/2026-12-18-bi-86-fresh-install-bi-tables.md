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

### Slice 1 (developer), 2026-12-18

Branch `fix/bi-86-fresh-install-bi-tables`, base `be6faeb40` (plan commit on
`91715b03a`).

Commits, in task order:

- `13ad13ccd` fix(BI-86): run tenant column ALTERs after the bi_folder CREATE (Task 1)
- `0499d81dc` test(BI-86): prove the BI bootstrap on an empty ClickHouse (Task 2)

Commands, run in `/home/shiro/rantai/wt-bi86/rust` with
`CARGO_TARGET_DIR=/home/shiro/rantai/cargo-target` exported and the existing
`~/.cargo/config.toml` unchanged (no `RUSTC_WRAPPER`/`RUSTFLAGS` override, no
`cargo clean`):

- Task 1, commit `13ad13ccd`:
  - `cargo fmt --check && cargo clippy -p lakehouse-bi --all-targets -- -D warnings`
    — pass, 0 warnings.
  - `cargo test -p lakehouse-bi` — unit: 684 passed, 0 failed, 4 ignored
    (688 total); `specs_match_typescript`: 1 passed, 0 failed; doc-tests:
    0 passed, 0 failed. (The Task 2 test was not in the tree yet.)
- Task 2, commit `0499d81dc`:
  - Before the fix (temporarily restored the old `ensure_tenant_columns`
    call position, keeping the test and dev-dependency):
    `cargo test -p lakehouse-bi the_bi_bootstrap_creates_every_table_on_an_empty_clickhouse_and_is_idempotent -- --nocapture`
    — 0 passed, 1 failed:
    ```
    thread 'store::tests::the_bi_bootstrap_creates_every_table_on_an_empty_clickhouse_and_is_idempotent' (642983) panicked at crates/lakehouse-bi/src/store.rs:6214:14:
    the bootstrap succeeds on an empty ClickHouse: Server("Code: 60. DB::Exception: Could not find table: bi_folder. (UNKNOWN_TABLE) (version 26.8.36.3 (official build))")
    test store::tests::the_bi_bootstrap_creates_every_table_on_an_empty_clickhouse_and_is_idempotent ... FAILED
    test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 688 filtered out
    ```
  - With the fix, same filtered command — 1 passed, 0 failed.
  - Final scoped checks: `cargo fmt --check` — clean (after `cargo fmt`);
    `cargo clippy -p lakehouse-bi --all-targets -- -D warnings` — pass,
    0 warnings; `cargo test -p lakehouse-bi` — unit: 685 passed, 0 failed,
    4 ignored; `specs_match_typescript`: 1 passed, 0 failed; doc-tests:
    0 passed, 0 failed.
- `git status` before each commit showed only the touched files:
  `rust/crates/lakehouse-bi/src/store.rs`, then `rust/Cargo.lock`,
  `rust/crates/lakehouse-bi/Cargo.toml` and
  `rust/crates/lakehouse-bi/src/store.rs`.

Dependency cycle: none. `lakehouse-test-support` depends only on
`testcontainers`, `testcontainers-modules`, `ctor`, `sqlx`, `tokio` and
`tracing`; it has no path dependency on `lakehouse-bi` (or any other
workspace crate).

ALTER audit (every `ALTER` reached by `ensure_bi_table_uncached`, including
its helpers, with the line of the `CREATE` it depends on; line numbers in
`rust/crates/lakehouse-bi/src/store.rs` at `0499d81dc`):

| ALTER line | Helper / call site | Table and column | CREATE line |
| --- | --- | --- | --- |
| 1043 | `ensure_bi_table_uncached` | `bi_chart.board` | 1030 `CREATE TABLE console.bi_chart` |
| 1056 | `ensure_bi_table_uncached` | `bi_board.layout_json` | 1048 `CREATE TABLE console.bi_board` |
| 1061 | `ensure_bi_table_uncached` | `bi_board.filters_json` | 1048 |
| 1066 | `ensure_bi_table_uncached` | `bi_board.public_token` | 1048 |
| 1071 | `ensure_bi_table_uncached` | `bi_board.embed_enabled` | 1048 |
| 1080 | `ensure_bi_table_uncached` | `bi_board.description` | 1048 |
| 1087 | `ensure_bi_table_uncached` | `bi_board.folder_id` | 1048 |
| 1092 | `ensure_bi_table_uncached` | `bi_board.created_by` | 1048 |
| 771 | `ensure_board_state_columns` | `bi_board.refresh_seconds` | 1048 |
| 778 | `ensure_board_state_columns` | `bi_board.grain` | 1048 |
| 785 | `ensure_board_state_columns` | `bi_board.params_json` | 1048 |
| 794 | `ensure_board_state_columns` | `bi_board.tabs_json` | 1048 |
| 799 | `ensure_board_state_columns` | `bi_board.phone_layout_json` | 1048 |
| 810 | `ensure_board_state_columns` (loop `theme`, `font`) | `bi_board.theme`, `bi_board.font` | 1048 |
| 821 | `ensure_board_state_columns` | `bi_board.cache_json` | 1048 |
| 1172 | `ensure_tenant_columns` (loop) | `bi_board.tenant_id` | 1048 |
| 1172 | `ensure_tenant_columns` (loop) | `bi_chart.tenant_id` | 1030 |
| 1172 | `ensure_tenant_columns` (loop) | `bi_folder.tenant_id` | 1120 `CREATE TABLE console.bi_folder` |
| 1192 | `ensure_organise_tables` | `bi_board.owner_id` | 1048 |
| 1201 | `ensure_organise_tables` | `bi_board.deleted_at` | 1048 |
| 1206 | `ensure_organise_tables` | `bi_board.deleted_by` | 1048 |
| 1211 | `ensure_organise_tables` | `bi_chart.deleted_at` | 1030 |
| 1216 | `ensure_organise_tables` | `bi_chart.deleted_by` | 1030 |
| 1223 | `ensure_organise_tables` | `bi_chart.deleted_with` | 1030 |
| 1228 | `ensure_organise_tables` | `bi_folder.owner_id` | 1120 |
| 1247 | `ensure_organise_tables` | `bi_board_version.label` | 1236 `CREATE TABLE console.bi_board_version` (inside the same helper, just above) |

Ordering after Task 1: `ensure_board_state_columns(ch)` at 1096 touches only
`bi_board` (CREATE at 1048, already executed); `ensure_tenant_columns(ch)` at
1135 sits directly after the `bi_folder` CREATE at 1120; `ensure_field_tables`
at 1148 has no ALTER (its CREATEs are at 966, 978, 989, 1000, 1012);
`ensure_organise_tables` at 1149 follows every target CREATE it owns
(`bi_board` 1048, `bi_chart` 1030, `bi_folder` 1120, and its own
`bi_board_version` 1236 before ALTER 1247); `copy_legacy_embed_state` at 1155
has no ALTER (its INSERT targets `bi_board_embed_event`, CREATE at 1110,
after every column is in place). `bi_source` (CREATE at 1140) and
`bi_user_item` (CREATE at 1253) have no ALTER.

Not verified:

- Full workspace verification (`cargo clippy/test --workspace`, TypeScript
  `typecheck`/`lint`/`test`, Python lints, Dagster `pytest`, compose
  `config`): not run, because the task rules scoped checks to
  `lakehouse-bi` only and this slice touches only that crate and
  `Cargo.lock`/`Cargo.toml`; CI runs the full workspace block.
- The reviewer's private dev-stack check (`GET /api/dashboard/boards`
  returns 200 and the missing tables exist): not run here; it is the
  reviewer's step and needs the private stack.

## Review

(planner appends here)

## Review

Planner (Claude Opus), 2026-12-18, on `e1af76a9b`.

- **Diff against the plan.**
  - Task 1 moves `ensure_tenant_columns` to directly after the `bi_folder`
    CREATE, with the `BI-86` reason at the call site.
  - The handoff's audit lists all 26 ALTERs with the CREATE each one depends
    on; none now runs before its table.
  - Task 2 adds a full-sentence test on a real empty ClickHouse
    (`lakehouse_test_support::clickhouse::start()`). It checks the twelve BI
    tables, checks `tenant_id` on `bi_folder`, `bi_board` and `bi_chart`, and
    runs the bootstrap a second time.
  - The dev-dependency adds no cycle.
- **Fails before, passes after.** The handoff quotes the test failing with
  `UNKNOWN_TABLE: bi_folder` with the old order, and passing with the fix.
- **On a real fresh install.** The private dev stack (fresh ClickHouse
  volume) ran this branch:
  - `GET /api/dashboard/boards` answered 200 on both consoles, where it had
    answered 500 before.
  - `console` now holds all 17 tables.
  - The API log has no `UNKNOWN_TABLE`.
  - Creating, reading and deleting a dashboard all answered 200.
- **Note, not blocking.** The test compares the set of `console` tables
  exactly. That holds because each `start()` is a new container. If the
  ClickHouse harness ever becomes reusable across tests, compare a subset
  instead.

No open `BLOCKER` or `SHOULD-FIX`.
