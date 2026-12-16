# DATA-72, DATA-73, GOV-27, UX-11, QS-17, QS-18, QS-19, SRC-49: QA group C findings

Base: `origin/main` at `5ad4fe826` (2026-12-16). Branch
`fix/group-c-qa-findings`. One pull request (product owner, 2026-12-16).
Every anchor below was read at `5ad4fe826`.

Planner and reviewer: Claude Opus. Developer: a separate non-Opus agent
(`AGENTS.md`, "Who plans, who writes, who reviews"). These are fixes to
existing screens, not a revamp, so the console-design exception does not
apply.

Backlog rows: `DATA-72`, `DATA-73`, `GOV-27`, `UX-11`, `QS-17`, `QS-18`,
`QS-19` come from docs PR #858; `SRC-49` is on `main`. Read each row in
`docs/core/BACKLOG.md` on the #858 branch before starting its task.

## Why

Group C of the "Pass with findings" round is eight QA cases. Each passed its
main check and left one or more findings. Nothing of it is fixed on `main`
(checked 2026-12-16), so every case needs code before a retest.

| QA case | Finding | Item |
|---|---|---|
| `LH-DATA-58-03` (Major) | Time travel dialog: Namespace menu empty for the role "QA GOV6 Narrow" | `DATA-73` |
| `LH-DATA-58-01` | Bronze table page: Rows 3,000 for a table whose current version holds 201,000 | `DATA-72` |
| `LH-UX-8-03` | Details panel: Rows 720 for a caller whose row filter leaves 660 | `GOV-27` |
| `LH-UX-8-01` | Catalog list shows the previous rows for 1–3 s after a sort or a cleared search | `UX-11` |
| `LH-UX-9-03` | A run stopped within ~2 s is missing from History; duration 25.7 s for a Stop at 5 s; small Saved/tab gaps | `QS-17`, `QS-18` |
| `LH-UX-9-04` | `bronze.<table>`, the Catalog's name, runs on neither engine | `QS-19` |
| `TC-1712` | REST Test connection passes with a wrong key; a 401 preview says "could not be read"; SQL Server TLS has two different messages | `SRC-49` (1)–(3) |
| `LH-SRC-6-53` | Badge stays Degraded after a recovery run until reload | `SRC-49` (4) |

### What the code does today

- **`DATA-73`.** `namespaces` (`rust/crates/lakehouse-api/src/routes/lakehouse.rs:635`)
  counts each namespace's readable tables under a 2 s budget
  (`bounded::run_with_budget`, `:671`). For a caller whose access is not
  `All` it keeps only the namespaces that finished with a count above 0
  (`:697-704`). A namespace that timed out (Bronze has 2,979 tables on
  staging) or errored disappears without a word. The dialog
  (`src/features/queries/time-travel-controls.tsx:97-119`) then shows an
  empty menu behind "Choose a namespace", with no message on an empty list
  or on an error.
- **`GOV-27`.** Rows and Size in the Details panel
  (`src/features/catalog/asset-about.tsx:303-312`) are physical counts:
  Gold `system.parts` (`routes/catalog.rs:1952`), Silver (`:1920`), Bronze
  the registry (`:3133`). The list rows carry the same `rows` (`:1786`,
  `:1920`, `:1952`). The Iceberg table detail
  (`routes/lakehouse.rs:346`, `table_detail_body`) also sends
  `stats.recordCount` (`:376`) and each snapshot's `summary.totalRecords`
  (`:317`). All of these reach a caller with a row filter on the table,
  which tells them how many rows are hidden from them. The caller's row
  filter is known through
  `PolicyEngineObligations::from_state(state).obligations_for_async(key, &principal.role_names)`
  (`rust/crates/lakehouse-api/src/policy_engine.rs:894`), already used by
  `governed_sample` (`routes/catalog.rs:2735-2737`).
- **`DATA-72`.** A Bronze asset's `rows` is `dataset_sync.total` from the
  registry (`routes/catalog.rs:3002-3018`, `:3133`). Iceberg enrichment
  (`apply_iceberg_enrichment`, `:1434`) never sets it. The page already
  loads the Iceberg table (`useIcebergTable`,
  `src/features/catalog/asset-storage.tsx:40`, used at
  `asset-detail-page.tsx:228`), whose `stats.recordCount` is the current
  snapshot's `total-records` (`rust/crates/lakehouse-iceberg/src/rest.rs:140`,
  `:157`). That count is not passed to `AssetDetails`.
- **`UX-11`.** `useInfiniteTableQuery` keeps the previous page as
  placeholder data (`src/hooks/use-infinite-table-query.ts:38`) and
  already spreads `isPlaceholderData`/`isFetching` to callers (`:54`).
  `catalog-page.tsx:140-160` reads only `isLoading`/`isFetchingNextPage`,
  and the render (`:451-480`) shows nothing during a refetch.
- **`QS-17`.** In `run_statement_with` (`routes/query.rs`), the limits read
  (`:2309-2310`), the policy rewrite (`:2337`) and the settings guard
  (`:2367`) run in the request future. The detached task that records a
  stopped run starts only at `run_engine_detached` (`:2390`, body `:1909`).
  The console's Stop (`use-query-studio.ts:1372`) cancels, then aborts the
  request after the answer or 2 s (`CANCEL_WAIT_MS`, `:229`). A Stop that
  lands before `:2390` drops the future, and nothing writes a row. The
  recorded duration is `call.started.elapsed()` (`:1936`), taken after the
  engine returns. A ClickHouse kill is `ASYNC`, and Trino has no kill
  (`:1899`), so the duration counts until the query actually ends, not
  until Stop. `mark_stopped` keeps an `Instant` that nothing reads
  (`query_limits.rs:257-269`).
- **`QS-18`.** (a) Saved rows have no row click
  (`saved-queries-page.tsx:273`); `DataTable` supports `onRowClick`
  (`src/components/data-table/data-table.tsx:100`). (b) `rememberSavedTab`
  (`src/lib/query-draft.ts:276`) sets `savedId` and `level`, never `name`.
  (c) A save stores `parameters` with `default` only
  (`save-query-page.tsx:177`), and an opened saved query starts with
  `values: {}` (`use-query-studio.ts:1564`). (d) Runs are component state
  (`use-query-studio.ts:324`); Saved, History and Save are separate routes,
  so leaving the Studio unmounts the hook and drops every result. (e) The
  tab bar is `overflow-x-auto [scrollbar-width:none]`
  (`query-tab-bar.tsx:77`), with no sign of the tabs past the edge.
- **`QS-19`.** Names are sent to the engine as written. Trino sends no
  session catalog (`lakehouse-trino/src/lib.rs:275`), so `bronze.x` has no
  catalog. ClickHouse has no database `bronze`, by design (BLD-3,
  `dagster/dispar_orchestrate/authored_factory.py:1066-1075`); Bronze is
  ``icecat_api.`bronze.x` `` (`ICEBERG_QUERY_DB`, `config.rs:835`). The
  policy key is already the same for all three spellings: `canonicalize`
  (`sql_rewrite.rs:793`) turns `iceberg.bronze.x`, ``icecat_api.`bronze.x` ``
  and `bronze.x` into `bronze.x` (tests `:919-926`).
- **`SRC-49`.**
  (1) The REST probe calls only `dial.base_url`
  (`rust/crates/lakehouse-api/src/connector_probe.rs:878`), and any 2xx
  passes (`:1036-1039`). A passing test writes `healthy` through
  `record_test_result`. The connector's declared endpoints
  (`RestDial.endpoints`, `lakehouse-store/src/ingest_spec.rs:375`, path
  relative to `base_url`, `:356-362`) are what the load and the preview
  call (`adapters/rest.py:598-640`).
  (2) A 401/403 in discovery: `ingest_errors.classify` already gives
  `SIGN_IN_REFUSED` (`ingest_errors.py:385-387`), but `_FROM_INGEST`
  (`dagster/dispar_orchestrate/discover.py:170-175`) has no entry for it,
  so it becomes `failed`, "The source could not be read."
  (3) SQL Server TLS: the probe says "TLS error"
  (`connector_probe.rs:682`); discovery maps `Tls(_)` to `Unreachable`
  (`connector_listing.rs:187-189`). The discovery vocabulary is closed
  (`lakehouse-store/src/connector_discovery.rs:180-207`) and has no TLS
  word.
  (4) `useRunCountWait` (`src/features/connectors/use-run-count-wait.ts:7-8`)
  reloads every 10 s for at most 3 minutes after a run ends. Health and
  `last_run_success_at` are set in one statement when the run-finished
  report arrives (`lakehouse-store/src/connectors.rs:1828-1852`). The one
  measured report delay is 66 s for a failure
  (`docs/superpowers/plans/2026-11-20-src-46-console-run-freshness.md:19`).
  The success report in `LH-SRC-6-53` came after more than 3 minutes. That
  delay has not been measured.

## Decisions (planner)

1. **`DATA-73`: for a narrowed caller, keep a namespace from its own grants.**
   For a caller whose access is not `All`, keep a namespace when its
   `TableAccess` (`table_access.rs:62`) names that schema: a whole-schema
   grant, or at least one `(schema, table)` pair. Drop it only when the
   count finished and found 0 readable tables. A namespace whose count
   timed out or errored stays, with `tableCount: null`, as it already does
   for an administrator (`namespaces_body`, `lakehouse.rs:244-254`). A
   namespace the grants do not name stays out, whatever the count: this is
   fail-closed. The grant was written by an administrator for this role,
   so showing the name of a schema it names leaks nothing. Keep the
   `SEC-20` tenant-reach rule as it is. Keep the 2 s budget.
   The console: when the list is empty, the dialog says "No namespace you
   can read" in the menu. On an error it shows the API's message (through
   the existing error helper), not an empty menu.
2. **`GOV-27`: hide the counts from a caller with a row filter, in the API.**
   When the caller has a row filter on the table (`obligations_for_async`
   gives `row_filter: Some(_)`), the API sends `rows: null` and
   `sizeBytes: null`, plus `countsWithheld: "row_filter"`. This applies
   to the asset detail (all three layers), the catalog list rows, and
   `table_detail` (`stats.recordCount`, each snapshot's
   `summary.totalRecords`, and the snapshot `added-records` /
   `deleted-records` style fields if `table_detail_body` sends any). If
   the obligations lookup fails, withhold as well (fail closed) and log
   the error under a reference (principle 4). A caller with no row filter
   sees exactly what they see today. The console shows "—" with the
   tooltip "Hidden: a row filter applies to you", wherever Rows or Size is
   shown. This hides the counts instead of saying they cover hidden rows:
   the owner's finding is a leak, and a label does not stop a leak.
3. **`DATA-72`: a Bronze table's Rows is the current Iceberg version's
   count.** When `useIcebergTable` has read the table and
   `stats.recordCount` is a number, Rows shows it. Otherwise Rows shows
   the registry count with "as of <registry date>" (`lastUpdated`). While
   the Iceberg read is still running, show the registry count with that
   label; do not show a spinner instead of a number. Decision 2 overrides
   this decision: a withheld count stays withheld. Silver and Gold do not
   change.
4. **`UX-11`: say the list is being replaced, and keep the sort menu.**
   While `isPlaceholderData` is true (a new sort, filter or search is
   loading, not the next page), the table rows are dimmed
   (`opacity-60`), the table carries `aria-busy="true"`, and the existing
   `Spinner` (`src/components/ui/spinner.tsx`) shows next to the result
   count. The header keeps its Asc/Desc/Reset menu: it also holds Reset,
   and a one-click toggle would change the shared `DataTableColumnHeader`
   for every table in the console. The backlog row leaves this to us; the
   owner may reverse it at review.
5. **`QS-17`: a stopped run is written once, whenever Stop lands, with
   the time to Stop.**
   - Run the whole statement, from the limits read through the engine
     call, in the detached task that `run_engine_detached` starts today.
     The request awaits the task's result. Dropping the request (the
     console's abort) then no longer cancels the rewrite.
   - Before the engine call, the task checks `run.is_stopped()`. A stopped
     run writes its row through `record_uncompleted_run` as `stopped` and
     does not call the engine.
   - `started` is taken when the statement starts (before the limits
     read), not after the rewrite.
   - The duration of a stopped run is the time from `started` to Stop:
     expose the `Instant` that `mark_stopped` keeps
     (`query_limits.rs:257-269`) and use it when present. Other runs keep
     `started.elapsed()`.
   - One row per run: add a test that a run stopped during the rewrite has
     exactly one History row, `stopped`. Keep `BI-63`'s tests
     (`tests/query_run_limits.rs:97`, `tests/query_cancel_route.rs`)
     passing unchanged.
   - Blocked and failed outcomes of the rewrite write their row exactly as
     they do today (`:2350`).
6. **`QS-18`.**
   - (a) A click on a Saved row opens it in the Studio
     (`/query-studio?saved=<id>`, the same as ⋯ → Open in Studio). Clicks
     on the ⋯ menu do not also open the row.
   - (b) After a save, the tab's name becomes the saved title.
   - (c) The save page fills each parameter's Default field with the
     tab's current value when the parameter has a value and no default.
     The field stays editable. When a saved query is opened, its tab
     starts with each parameter's default as its value.
   - (d) Keep each tab's runs in a module-level, in-memory store keyed by
     tab id, so leaving the Studio and coming back finds them. Never put
     them in `localStorage`: results can hold governed data. Clear the
     store on sign-out and when its tab closes.
   - (e) When tabs overflow, show a fade at the clipped edge and a button
     at each clipped side that scrolls the bar. Scroll the active tab into
     view when it changes. Both buttons need an accessible name.
7. **`QS-19`: accept `bronze.<table>` on both engines (owner,
   2026-12-16).** Before the tenant gate (`gate_targets`,
   `query.rs:283`, used at `:1370`) and before the policy rewrite, a
   two-part table reference whose schema is `bronze` (case-insensitive,
   quoted or not) is rewritten in the AST to the engine's Iceberg name:
   Trino `iceberg.bronze.<t>`, ClickHouse
   ``<ICEBERG_QUERY_DB>.`bronze.<t>` ``. Rewrite through the parsed
   statement, the same way `sql_rewrite.rs` already rewrites (never a
   string replace). The gate, the policies and History then see what they
   see for the full name today. History keeps the SQL as the user wrote
   it. Only `bronze` is rewritten. Silver and Gold names do not change.
   This also removes the main cause of `QS-16` for Bronze. `QS-16`
   itself stays out of scope.
8. **`SRC-49`.**
   - (1) When the REST connector declares endpoints, Test connection calls
     the first declared endpoint (`base_url` + `path`) with the
     credential. The URL goes through the same dial, resolver and redirect
     rules the base-URL call uses today. A 401/403 says the source refused
     the credential. With no declared endpoint the probe calls the base
     URL as today, and its message on success says that only the base URL
     was checked.
   - (2) Add `ingest_errors.SIGN_IN_REFUSED: SIGN_IN_REFUSED` to
     `_FROM_INGEST`, so a 401/403 preview says "The source refused the
     connector's credential."
   - (3) Add one discovery class, `tls_failed`, to the closed vocabulary
     in all three places that must agree: Rust `ErrorClass` and its
     `reason()` (`connector_discovery.rs`), Python's class list
     (`discover.py`), and the TS union (`src/services/contracts/connectors.ts:876`).
     The reason is "The TLS handshake with the source failed."
     `class_of_tiberius` maps `Tls(_)` to it, and `Io` stays `Unreachable`.
     Do the same for a TLS error in `class_of_sqlx` (`:153`). The test that
     the class lists match (`test_discover.py:131`) must cover it.
   - (4) Keep polling past 3 minutes: every 10 s for the first 3 minutes,
     then every 30 s up to 10 minutes after the run ended, while the page
     is visible. From the 3-minute mark the run area says "Health updates
     when the orchestrator reports the run." The 10 minutes is a
     **proposed** bound, not a measured one: the success-report delay has
     not been measured. The `LH-SRC-6-53` retest checks it.

## Tasks (one commit each, in this order)

Rust first, then Python, then TypeScript, then docs.

1. **`DATA-73` API.** Decision 1 in `namespaces`. Fix the doc comment at
   `lakehouse.rs:615-628`. Tests in
   `rust/crates/lakehouse-api/tests/lakehouse_tenant_scope.rs`, using
   `mount_namespaces` (`:207`):
   - a narrowed caller with a table grant in a namespace whose listing
     takes longer than the budget still gets that namespace, with
     `tableCount: null`;
   - a namespace the grants do not name is absent even when its count
     would time out;
   - a namespace the grants name but whose count finishes at 0 is absent.
2. **`GOV-27` API.** Decision 2 for the asset detail, the catalog list,
   and `table_detail`. Use one helper for "does this caller have a row
   filter on this table" (grep for an existing one first, rule 4). Tests
   next to the existing ones (`tests/table_access.rs` or
   `tests/catalog_grants.rs`, and the `catalog.rs` unit tests at
   `:5229-5238`):
   - a caller with a row filter gets `rows: null`, `sizeBytes: null`,
     `countsWithheld: "row_filter"` on detail and list;
   - the same caller gets null `recordCount`/`totalRecords` from
     `table_detail`;
   - a caller without a filter gets the numbers;
   - a failed obligations lookup withholds.
3. **`QS-17`.** Decision 5. Tests in `tests/query_run_limits.rs`:
   - a run stopped while its rewrite is still running has exactly one
     History row, `stopped`, and no engine call (use the slow-rewrite or
     a mock engine the file already uses);
   - a stopped run's recorded duration is the time to Stop, within a
     tolerance, and not the engine's end;
   - the existing `BI-63` tests pass unchanged.
4. **`QS-19`.** Decision 7. Unit tests in `sql_rewrite.rs` (next to
   `:904-926`) and one route test (`tests/query_tenant_scope.rs` or
   `explain_rewrite.rs`):
   - `select * from bronze.t` becomes `iceberg.bronze.t` on Trino and
     ``icecat_api.`bronze.t` `` on ClickHouse;
   - `BRONZE.t` and `"bronze"."t"` are rewritten too;
   - `silver.t`, `iceberg.bronze.t` and a CTE named `bronze` are not;
   - a mask and a row filter on `bronze.t` apply to the short name exactly
     as to the full name, on both engines;
   - a table outside the tenant's reach is refused with the short name as
     with the full name.
5. **`SRC-49` (1) and (3), Rust.** Decision 8 (1) in `probe_rest_with`,
   with tests next to `probe_rest_*` (`connector_probe.rs:3333`, `:3368`):
   - a declared endpoint is called with the key;
   - a 401 on it fails as a refused credential;
   - with no endpoint, the base URL is called and the message says so;
   - a redirect still fails.
   Decision 8 (3) in `connector_discovery.rs` and `connector_listing.rs`,
   with unit tests for `Tls` → `tls_failed` and `Io` → `unreachable`.
6. **`SRC-49` (2) and (3), Python.** Decisions 8 (2) and (3) in
   `discover.py`, with tests in `test_discover.py`:
   - a `requests.HTTPError` carrying 401, and one carrying 403, both
     classify as `sign_in_refused`;
   - the class-list test includes `tls_failed`.
   Test names are full sentences, with no network.
7. **Console: `DATA-73`, `GOV-27`, `DATA-72`.** Decisions 1–3 in
   `time-travel-controls.tsx`, `asset-about.tsx`, `asset-overview.tsx`
   and `asset-detail-page.tsx`, plus the contract fields
   (`src/services/contracts/assets.ts`, `lakehouse.ts`: `countsWithheld`,
   nullable counts). Tests in `time-travel-controls.test.tsx` (empty list,
   error) and `asset-detail-page.test.tsx`:
   - Iceberg count shown;
   - registry count with its date while the read runs;
   - withheld counts show "—" and the tooltip.
8. **Console: `UX-11`.** Decision 4 in `catalog-page.tsx`. Test in
   `catalog-page.test.tsx`: while placeholder data is shown, the table has
   `aria-busy="true"` and the spinner is present; neither is present after
   the new page arrives.
9. **Console: `QS-18`.** Decision 6 (a)–(e), with tests in
   `saved-queries-page.test.tsx`, `save-query-page.test.tsx`,
   `use-query-studio.test.ts` and `query-tab-bar.test.tsx`:
   - row click navigates; a ⋯ click does not;
   - the tab name equals the title after a save;
   - the default is prefilled from the current value;
   - an opened saved query starts with its defaults;
   - runs survive an unmount and remount of the hook and are gone after
     the tab closes;
   - the scroll buttons appear only when the bar overflows.
10. **Console: `SRC-49` (4) and the TS class union.** Decision 8 (3) in
    `contracts/connectors.ts` and wherever the union is matched
    exhaustively. Decision 8 (4) in `use-run-count-wait.ts`, with cases
    added to `use-run-count-wait.test.tsx`:
    - polling continues at 30 s after 3 minutes;
    - it stops at 10 minutes;
    - the note shows from 3 minutes;
    - polling stops as soon as the timestamp changes.
11. **Docs.**
    - Update every feature page in `docs/core/features/` whose text one
      of these changes makes false. Grep for "Time travel", "Rows",
      "History", "Test connection" and "could not be read".
    - Append the developer handoff to this file.
    - Do not change `BACKLOG.md` statuses: the reviewer does that after
      merge.

## Verification (developer)

Builds and tests run in GitHub CI only, never on this VM (product owner,
2026-12-14).
- Do not run `cargo build`, `cargo check`, `cargo clippy` or
  `cargo test` here.
- Per Rust commit, run `cd rust && cargo fmt --check`.
- Per TypeScript commit, run `bun run typecheck` and `bun run lint`. You
  may also run the touched test files with `bun run test <file>`.
- Per Python commit, run
  `(cd dagster && python -m pytest dispar_orchestrate/test_discover.py -q)`.

The handoff lists the commits and the commands you ran, with their
output. Mark everything CI will verify as *not verified*, with the reason
"builds and tests run in CI".

## Out of scope

- `QS-16` (engine switch keeps the other engine's name), `DATA-74` (a
  slow Iceberg read on the table page) and `BI-76`. They are in PR #858,
  are not group C, and are separate work. Decision 7 removes most of
  `QS-16` for Bronze.
- A one-click sort header (decision 4).
- Rewriting Silver or Gold names across engines.
- Measuring the run-finished report delay. That becomes a follow-up if the
  `LH-SRC-6-53` retest still sees a late badge at 10 minutes.
- `BACKLOG.md` statuses and the Lark writes. The reviewer handles them
  after the merge and the retest.

## Retest after deploy (planner)

- `LH-DATA-58-01`, `LH-DATA-58-03`, `LH-UX-8-01`, `LH-UX-8-03`,
  `LH-UX-9-03`, `LH-UX-9-04`, `TC-1712`, `LH-SRC-6-53` on staging, with
  the same roles as the owner's runs ("QA GOV6 Narrow" for 58-03, 8-03
  and 9-04).
- A case is written to Lark only once it is Pass.

## Handoff

### Handoff (developer, 2026-12-16)

Branch `fix/group-c-qa-findings`, base `5ad4fe826`. Eleven tasks, the plan's
order, one commit each (task 11 is this entry and the feature pages).

**Commits**

1. `cd1ee7a34` DATA-73 fix(api): a narrowed caller keeps a namespace their grants name when its count times out
2. `eb97903f2` GOV-27 fix(api): hide row counts and size from a caller behind a row filter
3. `98fa95f98` QS-17 fix(query): record a stopped run once, with the time to Stop
4. `b02d30a53` QS-19 feat(query): accept bronze.<table> on both engines
5. `0582efdd4` SRC-49 fix(connectors): test a REST connector's endpoint with its key; one TLS class
6. `40d37fcba` SRC-49 fix(discover): a 401 or 403 in discovery is sign_in_refused; add tls_failed
7. `995b48c86` DATA-73, GOV-27, DATA-72 feat(console): withheld counts, empty namespace list, Bronze row count
8. `60ff4d9f7` UX-11 feat(console): show that the catalog is re-sorting while old rows stay
9. `52540e174` QS-18 feat(console): open a saved row, keep tab runs, name saved tabs, show tab overflow
10. `7be4393f2` SRC-49 feat(console): keep waiting for a run's health up to 10 minutes; add tls_failed
11. docs: this entry and the feature pages under `docs/core/features/` (see the last commit)

**Commands run, with results**

- Rust, after each of commits 1 to 5: `cd rust && cargo fmt --check`, exit 0
  (`cargo fmt` was used first on lines I wrote that rustfmt moved).
- Python, commit 6: `python3 -m py_compile` on `discover.py` and
  `test_discover.py`, exit 0. Nothing else (see not verified).
- TypeScript, after commits 7 to 10: `bun run typecheck` exit 0 and
  `bun run lint` 0 errors, 14 warnings, all in files these commits do not
  touch (the same 14 on each run).
- Touched test files, run with `bun test <file>`:
  - commit 7: `time-travel-controls.test.tsx` and `asset-detail-page.test.tsx`, 32 pass, 0 fail;
  - commit 8: `catalog-page.test.tsx`, 25 pass, 0 fail;
  - commit 9: `src/features/queries` (30 files), 505 pass, 0 fail; `query-draft.test.ts` with
    `save-query-page.test.tsx`, 55 pass, 0 fail;
  - commit 10: `use-run-count-wait.test.tsx` with `connector-detail-page.test.tsx`, 55 pass, 0 fail.
- Environment: the worktree has no `node_modules`, so one is symlinked from a
  sibling checkout whose `package.json` matches (gitignored, never staged).

**Not verified (builds and tests run in CI)**

- Every Rust change: nothing was compiled, linted with clippy or tested. This
  includes the new tests in `lakehouse_tenant_scope.rs`, `query_run_limits.rs`,
  `explain_rewrite.rs`, `query_tenant_scope.rs`, the `sample_masking` module of
  `routes/catalog.rs`, the `bronze_short_names` unit tests, the `connector_probe.rs`
  and `connector_listing.rs` tests, and migration `0174`.
- The Python change: `pytest dispar_orchestrate/test_discover.py` was not run.
  `python` is not on the PATH and `python3` has no `pytest` or `dagster`.
- The full `bun run test` suite and `bun run build`. Only the touched files ran.
- `docker compose` was not touched.

**Where I interpreted the plan, or it did not match the code**

- **Plan gap, `SRC-49` (3).** The plan names three places for `tls_failed`.
  There is a fourth: the database CHECK `connector_discovery_class_check`.
  Without it a `tls_failed` row cannot be stored. I added migration
  `rust/migrations/0174_connector_discovery_tls_failed_class.sql` (drop and
  re-add the check with the new word). The number may clash with another
  branch; renumber on merge. `outcome_of_orchestrator_test` also needed an
  exhaustive arm for the new variant.
- **`GOV-27` helper.** The plan says `obligations_for_async`. That reads policies once
  per asset, which is costly on a list, so I added
  `PolicyEngineObligations::row_filtered_tables_async`, one read per request, with the same
  match rule (a non-blank row filter for a role the caller holds). A failed lookup
  withholds every count (fail closed). The body adds `countsWithheld: "row_filter"`
  so the console can say why.
- **`QS-17`.** `run_engine_detached` became a non-spawning `run_engine_and_record` inside a
  spawned `run_statement_task`, so the rewrite and the engine call are both recorded
  once. `#[allow(clippy::too_many_lines)]` is on `run_statement_task` with a reason. No test
  with a slow rewrite exists: the stop is simulated by marking the run stopped before the
  request starts.
- **`QS-19`.** The rewrite covers a table in `FROM` or `JOIN` (`TableFactor::Table`). A name in
  `DESCRIBE` or `SHOW COLUMNS` is not rewritten. The mask and row-filter equivalence is
  tested as key equivalence only.
- **`SRC-49` (1).** The REST probe calls the first endpoint's path with no page
  parameter; a source that needs one may answer differently from a real load.
- **`QS-18` (c).** The save page has no Default field (the Default field is in the Studio's
  parameter menu). The prefill is made in `saveParameters`, the data the Studio hands the
  save page, so what is saved carries the value; the Studio's own Default field stays
  editable and still wins. The existing test that asserted "no values on open" now asserts the
  defaults, as decision 6 (c) says. Loading SQL from the Saved list (`loadSql`) is not
  changed.
- **`QS-18` (d).** A tab with a statement still pending or running is not held. The store is
  keyed by the owner's draft key. Test files that mount the Studio now call `forgetAllRuns()`
  in `afterEach`, because the store is module memory shared by every test in the process.
- **`SRC-49` (4).** `useRunCountWait` now returns `{ onRunEnded, lateNote }`. A hidden tab skips
  its reads and the time still counts toward the 10 minutes. The note is shown on the Ingest
  tab; no page-level test waits 3 minutes, the hook's tests scale the times down.
- **`UX-11`.** The busy state is on a wrapper div around the table (`aria-busy`, dimmed, a
  spinner row "Updating results…"), not inside `DataTable`. The inner JSX was not
  re-indented, to keep the diff small.
- **Docs.** Edited only pages the changes made false or incomplete: `query-studio-editor.md`,
  `saved-queries.md`, `query-history.md`, `asset-page-depth.md`, `time-travel.md`,
  `connection-tests-internal-addresses.md`, `table-discovery-every-source.md`,
  `connector-operations.md`. `BACKLOG.md` is untouched.


### Handoff round 1 (developer)

Fixes for "Round 1" of the review, one commit per finding:

1. `2469599f1` GOV-27 fix(api): reword a comment the R11 lint read as a bare Iceberg count (`PR #859 review B1`)
2. `ad45e5e9f` GOV-27 fix(api): a three-part row-filter policy withholds the asset's counts (`PR #859 review B2`).
   `row_filtered_tables_async` stores `sql_rewrite::short_key_of` of the lowercased table, and
   `RowFilterGuard::withholds` reduces the asset key the same way. Tests added in `routes/catalog.rs`:
   a three-part policy on the asset detail, and the policy read returning `bronze.orders` for
   `Iceberg.Bronze.Orders` and `bronze.invoices` for a two-part policy, with the guard matching
   Bronze keys in any case. `table_detail` uses the same guard with its `{ns}.{table}` key; I did
   not add a separate `table_detail` route test (it needs a Lakekeeper mock), so that path is
   covered by the guard test only.
3. (next commit) SRC-49 fix(connectors): the REST test names the refused endpoint, not the base URL
   (`PR #859 review S3`), test `probe_rest_names_the_endpoint_when_its_path_changes_the_host`
   with the path `@other.example/x`.

Commands run:
- `python3 ops/lint/check_bare_iceberg_count.py` -> "R11 guard: no bare count() against a Bronze Iceberg table found." (before: failed at `catalog.rs:3730`)
- `python3 ops/lint/check_intra_package_imports.py` -> "OK: all intra-package dispar_orchestrate imports resolve"
- `cd rust && cargo fmt --check` -> exit 0 after each commit

Not verified (builds and tests run in CI): all Rust compilation, clippy and the new tests.

### Handoff round 2 (developer)

`R2-1` fixed in one commit (hash in `git log`: "SRC-49 fix(test): the OAuth flow mock answers the declared endpoint"):
`tests/connector_oauth_flow.rs` now mounts the access-token check on both `GET /api` and `GET /api/items`;
no assertion changed. I searched the Rust tests for other fixtures with declared endpoints: the rest
(`connector_discovery_routes.rs`, `routes/connectors.rs` `candidate_dial_info`, `ingest_spec.rs`,
`connector_listing.rs`, and the second dial in `connector_oauth_flow.rs`) are never dialled against a mock.

Commands: `cd rust && cargo fmt --check`, exit 0. Not verified (builds and tests run in CI): the test itself.

## Review

### Round 1 (planner, 2026-12-16, head `869c84fde`)

CI on the pushed head: `Repo lints` red, so every Rust build/clippy/test
job was skipped; `Rust · fmt`, `cargo audit`, `cargo deny`, gitleaks and
dependency review green; the frontend job still running at the time of
writing. Rust has therefore not compiled anywhere yet.

Read and accepted: `DATA-73` (`names_schema` keeps only granted schemas, a
finished 0 still drops), `QS-17` (whole statement in the detached task, a
pre-stopped run skips the engine, duration to Stop), `QS-19` (AST rewrite of
two-part `bronze.*` before the tenant gate and the policy rewrite; History
keeps the written SQL), `SRC-49` (1) (the endpoint URL still goes through
`pinned_http_client`, whose `url_names_target` refuses a path that changes
the host or adds userinfo), the in-memory run store (cleared on sign-out
and tab close, keyed by owner), migration `0174` (no number clash on any
remote branch).

1. **BLOCKER: the R11 guard fails on a comment.**
   `ops/lint/check_bare_iceberg_count.py` reads "withholds every count
   (fail closed)" at `rust/crates/lakehouse-api/src/routes/catalog.rs:3730`
   as a bare `count(` near the Bronze marker of `bronze_table_key`. That is
   the `Repo lints` failure, and it is what skips the Rust jobs. Reword the
   comment so `count` is not followed by `(`. Do not change the guard
   (rule 2). Check it with
   `python3 ops/lint/check_bare_iceberg_count.py`.
2. **BLOCKER: `GOV-27` misses a three-part policy.**
   `row_filtered_tables_async` (`policy_engine.rs:984`) keeps
   `c.table.to_ascii_lowercase()` as written, and `RowFilterGuard::withholds`
   compares it with the asset's two-part key (`bronze.x`, `serving.mart_x`)
   or `table_detail`'s `{ns}.{table}`. A row filter authored on
   `iceberg.bronze.x` (three-part policies are allowed, `BI-44` slice 2,
   `policy_engine.rs:472`) therefore never matches, and that caller still
   sees the counts: the leak `GOV-27` closes stays open for those policies.
   Fix: store each policy's two-part key (`sql_rewrite::short_key_of`,
   lowercased) in the set, and compare against the asset key lowercased
   and reduced the same way. Withholding for a three-part policy on any
   catalog is the fail-closed reading. Cite `PR #859 review B2` at the fix.
   Add tests:
   - a three-part row-filter policy on `iceberg.bronze.<t>` withholds the
     Bronze asset's counts and `table_detail`'s;
   - a two-part policy still does, as now.
3. **SHOULD-FIX: the REST probe's misconfiguration message.** When the
   declared endpoint makes `pinned_http_client` refuse the URL, the message
   still says the `baseUrl` is wrong (`connector_probe.rs:1142`). Say which
   one was refused: the endpoint path or the base URL. Add a test with an
   endpoint path such as `@other.example/x`, which also proves the refusal.

Re-run after the fixes: `cargo fmt --check`, the R11 and intra-package
lints, `bun run typecheck` and `bun run lint` if TS is touched.

### Round 2 (planner, 2026-12-16, head `ffa99e375`, PR marked ready so the heavy jobs ran)

Round 1 findings 1–3 are fixed. CI on `ffa99e375`: every job is green except
`Rust · test 1/6`. Its one failure in 1,575 tests is
`connector_oauth_flow::the_test_refreshes_and_keeps_a_refresh_token_the_provider_rotated`
(`tests/connector_oauth_flow.rs:759`), with the message "REST request
rejected: HTTP 404".

1. **BLOCKER: the OAuth fixture mocks only the base URL.** The fixture
   declares `endpoints: [{ "path": "/items" }]` on `baseUrl` `<mock>/api`
   (`:219-222`), but mounts only `GET /api` (`:186-187`). Test connection
   now calls the first declared endpoint (decision 8 (1)), so it gets a 404.
   The code is right; the test's mock predates the decision. Move (or add)
   the mock to `GET /api/items`, keeping the access-token check it has. Do
   not change the assertions. Grep the other test files for REST fixtures
   whose mock does not answer their declared endpoint (rule 6). Cite
   `PR #859 review R2-1` in the commit body and say why the test changed
   (rule 2).

### Round 2 closed (planner, head `b00b5ef02`)

`R2-1` is fixed in `455cce665`: the mock answers `/api` and `/api/items`
with the same token check, and no assertion changed. The other REST fixtures
with declared endpoints never dial a mock. CI on `b00b5ef02` (the PR is not
a draft, so the heavy jobs ran): 50 checks pass, 1 skipped, 0 failing. That
includes `Rust · build`, `clippy`, `MSRV`, `test 1/6`–`6/6`, the G1–G10 and
SRC gates, both Dagster jobs and the frontend job. No `BLOCKER` is open.

Left for after the merge (reviewer):
- `BACKLOG.md`: set Status, PR #859 and the Shipped date for the eight items
  once PR #858 is merged.
- Deploy to staging.
- Retest the eight cases.
- Lark: write only the cases that are Pass.
