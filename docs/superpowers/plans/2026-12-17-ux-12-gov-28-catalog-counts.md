# UX-12, GOV-28: the Catalog footer while a list reloads, and row counts in the tables list

Planner: Claude Opus. Developer: a non-Opus agent. Base: `origin/main`
`e43a0c725`. Branch: `fix/ux-12-gov-28-catalog-counts`. One PR.

Source: the group C staging retest of 2026-12-17 (build `9995e308`), QA
`LH-UX-8-01` (`UX-12`) and `LH-UX-8-03` (`GOV-28`). Both items are Todo in
`docs/core/BACKLOG.md` (docs PR #868).

## What the code does today

- **`UX-12`.** While a new sort or search loads, the Catalog keeps the old
  rows as placeholder data and says so: `replacing` at
  `src/features/catalog/catalog-page.tsx:340` drives `aria-busy` and
  "Updating results…" (`:464`, `:474`, `UX-11`). The footer does not know:
  `infiniteState` (`:342-352`) carries `hasNextPage` and `loadedCount` of the
  old rows, and `DataTableInfiniteFooter`
  (`src/components/data-table/data-table-infinite-footer.tsx:52`) writes
  " · End of list" whenever `hasNextPage` is false. On staging it read
  "Showing 50 of 3,341 · End of list" during the reload, which is not true of
  the list that is coming.
- **`GOV-28`.** `GET /api/lakehouse/tables` (`tables`,
  `rust/crates/lakehouse-api/src/routes/lakehouse.rs:748`) builds each row with
  `table_row` (`:264`), which sends `recordCount` and `totalBytes` from the
  Iceberg summary. `table_detail` (`:810`) already withholds them for a caller
  behind a row filter on the table (`GOV-27`: `RowFilterGuard::for_principal`
  `...withholds(...)` at `:827`, `withhold_table_counts` at `:866`). The list
  does not, so QA GOV6 Narrow gets `recordCount: 20` for `qa_gov6_allow`,
  whose filter leaves it 16 rows.

## Decisions (planner)

1. **`UX-12`: the footer makes no final claim while the list is being
   replaced.** Add an optional `isReplacing?: boolean` to
   `DataTableInfiniteState`. When it is true the footer leaves out
   " · End of list" (the count of the rows on screen may stay; it is what is
   on screen). The Catalog passes `isReplacing: replacing`. Other tables that
   do not pass it behave as today. No new text: "Updating results…" already
   says the list is changing.
2. **`GOV-28`: the list withholds the same fields the detail withholds.**
   In `tables`, read `RowFilterGuard::for_principal` once per request (not per
   table), and for each row whose `"{namespace}.{name}"` the guard withholds,
   set `recordCount` and `totalBytes` to `null` and add
   `"countsWithheld": "row_filter"` to that row, the marker `GOV-27` uses.
   `fileCount`, `formatVersion`, snapshot id and time stay. A failed policy
   lookup withholds for every row (`withholds` already answers true then):
   fail closed. Keep `tables_body`/`table_row` pure: pass the guard's answer
   in (for example a set of withheld names, or a closure), so a unit test can
   assert it without a policy engine.
3. **Console.** If any console screen reads `recordCount` or `totalBytes`
   from this list, it must show the same dash and reason the Catalog shows
   for `countsWithheld` (`GOV-27`, `src/features/catalog/asset-about.tsx`);
   grep before deciding. If none does, change no screen and say so in the
   handoff.

## Tasks (one commit each, in this order)

1. **`GOV-28` API.** Decision 2. Unit tests in `lakehouse.rs`'s test module:
   a withheld row has `recordCount` and `totalBytes` null and
   `countsWithheld: "row_filter"`; a row not withheld keeps its numbers and
   has no marker; a row whose summary never loaded is unchanged (already all
   null). Update the `tables` doc comment and the module doc where it
   describes the fields. *Check:* `cargo fmt --check`, plus CI's
   clippy and tests on the PR (no cargo build on the VM: see below).
2. **Console for `GOV-28`** (only if decision 3 finds a reader). Contract
   type in `src/services/contracts/` gets `countsWithheld?: "row_filter" | string`
   on the table row, and the reader shows the dash. *Check:* `bun run
   typecheck`, `bun run lint`, the touched test files.
3. **`UX-12`.** Decision 1. Tests: in the footer's own test (create
   `data-table-infinite-footer.test.tsx` if none exists), "End of list" is
   shown when `hasNextPage` is false and `isReplacing` is not set, and not
   shown when `isReplacing` is true; in `catalog-page.test.tsx`, next to the
   `UX-11` test (`:505-532`), "End of list" is absent while "Updating
   results…" is shown and back after the new rows arrive. *Check:* `bun run
   typecheck`, `bun run lint`, `bun run test` for the touched files.
4. **Docs.** `docs/core/BACKLOG.md`: leave the rows to the reviewer (they are
   set after merge). Append the Handoff below.

## Build rule on this machine

No `cargo build`, `cargo clippy`, `cargo test` or `cargo check` on this VM
(owner rule): Rust is verified by CI on the PR. `cargo fmt --check` is
allowed. TypeScript checks run locally with `bun`.

## Out of scope

- The namespaces list and any other count source (`GOV-27` covered the
  Catalog; this item is the tables list only).
- The Iceberg detail's slowness (`DATA-74`).
- Any change to "Updating results…" or the dimming (`UX-11`, accepted).

## Handoff

### Slice 1 (developer)

Commits:

- `b5d74f53a` GOV-28 fix(api): the tables list withholds row counts for a row-filtered caller
- `df511e594` UX-12 fix(console): the list footer makes no End of list claim while the list is replaced
- Task 2 has no commit (see decision 3). Task 4 is this entry.

Commands run:

- `cd rust && cargo fmt --check -p lakehouse-api`: clean (after `cargo fmt -p lakehouse-api`, which changed only my hunk in `lakehouse.rs`).
- `bun install --frozen-lockfile`: 717 packages installed.
- `bun run typecheck`: no errors.
- `bun run lint`: 0 errors, 14 warnings, none in a file I touched (not checked file by file; `bunx` is absent here).
- `bun test src/components/data-table/data-table-infinite-footer.test.tsx src/features/catalog/catalog-page.test.tsx`: 27 pass, 0 fail.

Not verified: all Rust. No `cargo check`, `clippy` or `test` was run (owner rule, no Rust builds on this VM), so the new tests `tables_body_withholds_counts_for_a_row_filtered_table_only` and `tables_body_leaves_an_unloaded_table_unchanged_when_nothing_is_withheld`, and the three updated `tables_body(..., |_| false)` call sites, have not been compiled. CI must verify. The full `bun run test` was not run, only the two touched files.

Design notes: `tables_body` takes `withholds: impl Fn(&str) -> bool` over `"{namespace}.{name}"`; the handler builds one `RowFilterGuard` per request and passes `|key| guard.withholds(Some(key))`. A withheld row that never loaded still gets `countsWithheld: "row_filter"` (its numbers were already null). The nulling lives in `withhold_row_counts`, next to `withhold_table_counts`.

Decision 3 finding: no console code reads `recordCount` or `totalBytes` from `GET /api/lakehouse/tables`. The only callers of `lakehouseService.listTables` are `system-status-sections.tsx` (table name and link only), `time-travel-controls.tsx` and `pipeline-editor-panes.tsx` (names), and `lib/system-status.ts` (identity). The `recordCount`/`totalBytes` readers (`table-detail-page.tsx`, `asset-storage.tsx`, `asset-overview.tsx`) read the detail's `stats`, which `GOV-27` already handles. So task 2 changed no screen and no contract (`LakehouseTableSummary` has no `countsWithheld` field).

Mismatch with the plan: none.


## Review

(planner appends here)

### Review round 1 (planner, 2026-12-17)

Diff `origin/main..fe237d226` read against the plan and `AGENTS.md`.

- Decision 1 (`UX-12`): `isReplacing` is optional, only the Catalog passes
  it, and the footer keeps the count of the rows on screen. Tests cover the
  footer alone and the Catalog during and after a reload. OK.
- Decision 2 (`GOV-28`): one `RowFilterGuard` per request, `withholds` gets
  the `"{namespace}.{name}"` key (the guard reduces it with `short_key_of`),
  a failed lookup withholds every row, `tables_body` stays pure. The test
  struct literals match `TableSummary`/`TableStats` on this base
  (`column_count`, `Option<u64>` stats), and every caller of `tables_body`
  was updated. OK.
- Decision 3: no console reader of the list's counts; checked the four
  `listTables` callers named in the handoff. OK.

No `BLOCKER`, no `SHOULD-FIX`. Rust is not compiled on this machine (owner
rule): the PR's CI run is the compile and test check; the PR is opened
ready, not draft, so the Rust jobs run (`OPS-38`).
