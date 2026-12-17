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

(developer appends here)

## Review

(planner appends here)
