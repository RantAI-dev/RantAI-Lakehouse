# SRC-77: a removed column on a Replace table says the old values are not kept

Backlog: `SRC-77` (Task, P3). QA: `LH-SRC-8-02` (retest 2026-11-19, finding 1, Major per tester).
Base: `origin/main` at `49ac9b023`. Branch: `fix/src-77-replace-drop-notice`.
Planner/reviewer: Opus. Developer: a non-Opus agent.

## The problem

After a column is removed at the source and the removal is approved, a table
in "Replace all rows" mode (`replace`) or "Replace all rows, one per key"
(`replace_dedup`) keeps the column, marked inactive, but every row holds
`NULL` in it: each run rewrites the whole table from the source, which no
longer has the column. The feature page (`docs/core/features/source-schema-changes.md`
row 4 and checklist row 8) promises "the column and its old values". The old
values are still readable through time travel (an earlier snapshot).

## Decisions (product owner, 2026-12-22)

- **D1.** Option "honest notice", not "keep the old values": the loader is not
  changed. A Replace table cannot keep values the source no longer sends.
- **D2.** Where it is said: on the connector's Schema changes tab, in the
  pending `column_removed` row of a table whose load mode is `replace` or
  `replace_dedup` (an object with no `loadMode` is `replace`, the console's
  `DEFAULT_LOAD_MODE`), before the user presses Approve. One fixed sentence:
  "This table is replaced on every run, so after approval the column stays,
  marked inactive, but holds no values. Earlier values stay readable in the
  table's earlier versions (time travel)."
- **D3.** Incremental, append, history and dedup-incremental tables keep
  their old rows, so they get no sentence.
- **D4.** Feature page: decision row 11 records D1–D3; "What the user can do"
  row 4 and checklist row 8 say "old values kept, except for a table replaced
  on every run (decision 11)". Limits gets one line.

## Anchors (verified at `49ac9b023`)

- `src/features/connectors/connector-schema-changes-panel.tsx:93` `changeDetail`
  (`column_removed` case at :102), `PendingGroup` at :136, panel props at :300.
- `src/features/connectors/connector-detail-page.tsx:278` the page already
  reads the ingest spec (`connectorService.getIngestSpec`); the panel is
  rendered at :507.
- `src/features/connectors/connector-ingest-panel.tsx:145` `DEFAULT_LOAD_MODE`.
- `docs/core/features/source-schema-changes.md` rows 4 (:30), decisions table
  (:50–:60), checklist row 8 (:116).

## Tasks

1. **Panel prop + sentence.** Pass the set of source object names whose load
   mode is `replace`/`replace_dedup` (missing = `replace`) from the detail page
   to `ConnectorSchemaChangesPanel` (new optional prop, derived from the
   ingest spec the page already holds; no new request). Show the D2 sentence
   under a pending `column_removed` change whose `objectName` is in the set.
   Reuse `DEFAULT_LOAD_MODE` (export it if needed) instead of repeating
   `"replace"` (AGENTS rule 4). Cite `SRC-77` (QA `LH-SRC-8-02`) at the site.
   *Check:* panel tests: sentence shown for `replace`, `replace_dedup` and an
   object without `loadMode`; absent for `incremental` and `append`; absent on
   a `column_added` change.
2. **Feature page.** D4 edits in `docs/core/features/source-schema-changes.md`.
   *Check:* the page names decision 11 in row 4, checklist row 8 and Limits.

## Verification

`bun run typecheck && bun run lint && bun run test` runs on GitHub CI (owner:
no builds on this VM). Locally only `bunx vitest run` / `bun test` on the
touched test file if it does not need a build. No Rust, Python or compose
change.

## Out of scope

Keeping old values in a Replace table (loader change); the other Minor
findings of `LH-SRC-8-02` retest (2)–(5).

## Handoff

Slice 1 (tasks 1 and 2), branch `fix/src-77-replace-drop-notice`.

- `884d955cd` SRC-77 feat(connectors): panel prop `replacedTables`, exported `REPLACE_DROP_NOTE` and `replacedTableNames(objects)`; the detail page derives the set from the ingest spec it already reads; `DEFAULT_LOAD_MODE` exported from the ingest panel and reused. The sentence shows under a pending change group that has a `column_removed` change, only when the table is in the set and the group is not a notice.
- The docs commit (the SHA is in the git log) edits the feature page: decision 11, row 4, checklist row 8, one Limits line.

Commands run:

- `bun test src/features/connectors/connector-schema-changes-panel.test.tsx` (with `node_modules` symlinked from `/home/hv/lakehouse`, not committed): 24 pass, 0 fail. The 4 new tests cover the set (replace, replace_dedup, no loadMode in; incremental, append, history, incremental_dedup out), sentence shown, absent outside the set, absent on `column_added`.
- `node_modules/.bin/tsc --noEmit -p .`: 60 errors, none under `src/features/connectors`; all are missing modules (for example `@tiptap/*`) in the shared `node_modules`, so not a clean run.

Not verified: `bun run lint`, full `bun run test`, a clean typecheck, any browser check (CI). The test for the detail page wiring (ingest spec to prop) was not added; the plan asked only for panel tests.

## Review

### Round 1 (planner, 2026-12-22, head `9dcfd669e`)

Diff read against the plan and AGENTS.md. No `BLOCKER`, no `SHOULD-FIX`.

- Checked: the schema change's `objectName` is the source object's `name`
  (`dagster/dispar_orchestrate/ingest_factory.py:778` posts `obj["name"]`),
  so the set built from `sourceObjects[].name` matches `group.objectName`.
- Checked: no new request; `DEFAULT_LOAD_MODE` is reused, not repeated.
- Nit (not blocking): the `replacedTables` prop doc says "see
  `replacedTables`"; it means `replacedTableNames`.
- Verification: the full frontend block (`bun run typecheck`, `lint`,
  `test`) runs on the PR's GitHub CI (owner: no builds on this VM); the
  developer's local run is one test file (24 pass).
