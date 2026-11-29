# `BLD-1` part 1, last slice: the pipeline as text

Planner and reviewer: Claude Opus. Developer: a separate Opus developer agent
(new console UI, product owner's rule of 2026-11-04). The reviewer does not
write the code (`AGENTS.md`).

Branch: **`feat/bld-1-console-finish`**, off `origin/main` at `dc11cb958`,
shared with `BLD-17`'s console slice (S2 of
`2026-11-20-bld-17-publish-step.md`), because the text must hold what that
slice adds. Console only: no Rust, no migration, no API change. One PR, merged
after `BLD-17` S1 (`feat/bld-17-publish-api`).

Spec: `docs/core/specs/bld-1.md` ("The pipeline as text"). Feature page:
`docs/core/features/pipeline-joins-and-sql.md`, capability 8, decision 10,
acceptance `BLD-1-AC13`.

## 0. Re-anchored 2026-11-29 (read this first)

Written at `2306e7302`, before `BLD-16` (#619), `BLD-12` (#715) and `BLD-17`.
Re-anchored at `dc11cb958`; every `file:line` below was read there. What
changed:

- The text must cover **every pipeline feature that exists when it merges**:
  part 1's inputs, transform and SQL steps, schedule and target lag; part 2's
  `join`, `aggregate` and `filter` form steps (`BLD-16`); `BLD-12`'s
  materialization (`batch`/`incremental`, `append`/`partition_replace`, cursor
  column, partition granularity, lookback); `BLD-17`'s `published` steps and
  `onColumnChange`. X2 below is the whole shape.
- The "wait for the owner to look at S3 in a browser" gate is lifted: the
  owner authorised finishing all of `BLD-1` with planner defaults on
  2026-11-29. The browser check is acceptance row `BLD-1-AC13`.
- `yaml@2.9.1` is already in `bun.lock` as a transitive dependency; X1 makes
  it a direct one at that version, so the lockfile change is one line in the
  root's dependency list.
- The product owner's decisions 8 and 18 (no refresh choice; Kind removed from
  the page) were superseded by `BLD-12`, which put Kind and its fields back on
  the page. The text holds them because the page holds them.
- The product owner authorised proceeding with the planner defaults X1 to X12
  below; they go on the feature page as decisions for acceptance.

## 1. The problem

Decision 10 (product owner, 2026-11-12): a pipeline exists as one text file
that can be copied and used to make a pipeline, as a Snowflake, Databricks or
dbt pipeline does. Today the only text is the read view's "Stored definition":
the API's JSON, read-only, with a SQL step on one line of escapes
(`pipeline-definition.tsx:462-469`).

## 2. Decisions (planner defaults, owner-authorised 2026-11-29)

- **X1. The format is YAML.** A SQL step is the reason: in YAML it is a block
  of plain lines, in JSON it is one line of `\n`. The console gains one direct
  dependency, `yaml` (`bun add yaml@2.9.1`, already in the lockfile), used in
  one file (X3). If CI's dependency check refuses it, the developer stops and
  reports; the format is not changed to get green.

- **X2. What the text holds.** Every key below, in this order, always. A key
  whose value is the default is still written (the text says what the
  pipeline does, not what differs), except the optional ones marked so.

  ```yaml
  version: 1
  name: sales_by_country
  description: Revenue per country, paid orders only.   # optional; "" omitted
  inputs:
    - name: orders
      zone: bronze
      table: orders
    - name: customers
      zone: bronze
      table: customers
  steps:
    - name: paid
      kind: filter
      reads: orders
      match: all
      conditions:
        - column: status
          operator: "="
          value: paid
    - name: joined
      kind: join
      left: paid
      right: customers
      joinType: left
      "on":
        - left: customer_id
          right: id
      columns:
        - side: left
          column: amount
        - side: right
          column: country
    - name: by_country
      kind: sql
      sql: |
        SELECT country, sum(amount) AS revenue
        FROM joined
        GROUP BY country
  published:                     # BLD-17; [] when none
    - step: paid
      zone: silver
      table: sales_by_country_paid
  output:
    zone: silver
    table: sales_by_country
    onColumnChange: add          # BLD-17: fail | add | replace
  materialization:               # BLD-12
    kind: incremental            # batch | incremental
    strategy: partition_replace  # append | partition_replace (incremental only)
    cursor: order_date           # incremental only
    partitionBy: day             # day | month (partition_replace only)
    lookbackHours: 48            # partition_replace only
  schedule: "0 * * * *"          # "" = manual only
  targetLag:                     # optional; absent = none
    minutes: 60                  # or: downstream: true
  ```

  - `inputs` and `steps` are the API's own shape (part 1 D1, part 2 J2),
    field names and all, so the text and the request body cannot drift. Each
    step kind's fields are its `PipelineStep` variant's fields
    (`services/contracts/pipelines.ts:273`), in the order the contract lists
    them; `transform` keeps `transforms` as a list of strings; `aggregate`
    keeps `groupBy`, `measures`, `havingMatch`, `having`. A step of a kind the
    console does not know is written with the fields it was stored with and
    read back the same (S3 review R1-S2).
  - `published` steps name a step by name, as the API does; `output` holds the
    target and the column choice; `materialization` holds the keys the
    settings tab shows for the chosen kind and **only** those (a `batch`
    pipeline writes `kind: batch` alone; reading a `batch` with a `cursor` is
    a problem, not a silent drop).
  - `steps: []` is a plain copy of the one input (`BLD-10` D2); Apply sets the
    editor's plain-copy choice from it.
  - **Not in the text, and the tab says so in one line:** the connector, the
    re-upload and connector-load trigger switches, the extra upstreams
    (`dependsOn`), who the pipeline reads as, its status, its owner and its
    retry count. They name things of one installation (ids, people) or are not
    on the editor; the text is what the pipeline computes and when.

- **X3. One pure module, `src/lib/pipeline-text.ts`.** `pipelineText(values)`
  writes the text from a `PipelineTextValues` object (the editor's
  `EditorState` (`src/lib/pipeline-editor.ts:194`) with its published entries,
  the output settings, the materialization settings, the name, description,
  schedule, target lag and column choice). `parsePipelineText(text)` returns
  either those values or a list of problems. Writing then reading gives the
  same values; reading then writing a text this module wrote gives the same
  text, byte for byte.
  A problem is fixed text written here with a path and, where the parser gives
  one, a line: `steps[1].sql: a SQL step needs "sql"`. Refused, each with its
  own sentence: text that is not YAML; more than one document; `version`
  missing or not 1; a missing key; a value of the wrong type; a value outside
  its list (`joinType`, `match`, `onColumnChange`, `kind`, `strategy`,
  `partitionBy`); a key the format does not have (an unknown key is refused,
  not ignored, so a typo is not lost silently); a key that does not apply
  (`cursor` under `batch`). YAML aliases and anchors are refused (a text is
  data from a clipboard; `yaml`'s `maxAliasCount: 0`), and so is any tag.
  This module checks the shape only. Part 1 D2's limits, the names a step may
  read and everything else stay with `editorProblems` (`:611`) and the API,
  which run after the text is applied.
  The values are typed with the contracts' types, never `any`.

- **X4. A third tab in the editor: Text.** After Build and Schedule and
  settings (`pipeline-editor.tsx:848-849`).
  - It shows the text of the editor's current state in a plain code editor
    (`@uiw/react-codemirror`, already a dependency, no language extension; no
    YAML highlighting package is added; mounted as `src/components/sql-editor.tsx`
    mounts it).
  - **Copy** and **Download** (`<name>.pipeline.yml`).
  - Editing the text changes nothing until **Apply**. Apply reads the text
    (X3); with no problem it replaces the inputs, steps, published steps,
    output, column choice, materialization, schedule and description of the
    editor's state, and on Create the name and the target lag too. A problem is
    listed under the editor with its path and line, and nothing is replaced.
    **Discard** puts the state's text back.
  - On Edit the name is fixed, as it is on the page: a text whose `name`
    differs is refused with "a saved pipeline keeps its name". The target lag
    is set on the pipeline page, not in the editor: on Edit a `targetLag` that
    differs from the stored one is refused with "change the target lag on the
    pipeline page".
  - Apply does not save. After it the page behaves as after any edit: the rail
    shows the new items, the page's rules flag what is wrong, D17a's sentence
    appears when the inputs or steps of someone else's pipeline changed.
  - While the text holds edits that are not applied, Save is not offered:
    `saveBlockers` (`pipeline-editor.ts:762`) gains "Apply or discard the
    text". What is saved is always what the other tabs show.
  - With a connector, the page's existing rule stands: it already flags a
    second input and a table that is not the connector's.

- **X5. Making a pipeline from a text** (`BLD-1-AC13`) is Create pipeline,
  the Text tab, paste, Apply, Save. The create body carries `targetLag` from
  the text (`CreatePipelineInput.targetLag`, `contracts/pipelines.ts:425`). No
  file upload in this slice.

- **X6. The read view shows the text.** The "Stored definition" panel
  (`pipeline-definition.tsx:462-469`) shows the text form with a Copy button
  in place of the API's JSON.

- **X7. Nothing else changes.** No API route takes YAML; the assistant keeps
  writing `inputs` and `steps` through `create_pipeline`.

- **X8. Old pipelines.** A pipeline stored before `BLD-17` has no `published`
  and no `onColumnChange` on the wire; the text writes `published: []` and the
  choice the API reports (`replace` for those rows, P10), never a guessed one.

## 3. Anchors (`origin/main` at `dc11cb958`)

- `src/lib/pipeline-editor.ts`: `EditorState` `:194`, `editorStateFrom`
  `:215`, `knownStep` `:144`, `OutputSettings` `:567`, `editorProblems` `:611`,
  `saveBlockers` `:762`, `definitionBody` `:792`, `definitionChanged` `:864`.
- `src/features/pipelines/pipeline-editor.tsx`: materialization state
  `:166-176`; plain copy `:150`; the create and update bodies `:370-413`;
  blockers `:480`; the tabs `:848-849`, `:851`, `:957`.
- `src/features/pipelines/pipeline-definition.tsx`: "Stored definition"
  `:462-469`.
- `src/services/contracts/pipelines.ts`: `TargetLag` `:21`, `PipelineStep`
  `:273`, `AuthoredDefinition` `:293`, `CreatePipelineInput` `:391`,
  `UpdatePipelineInput` `:438`.
- `src/components/patterns/code-view.tsx` (`CodeView`),
  `src/components/sql-editor.tsx` (how CodeMirror is mounted).

## 4. Tasks

On `feat/bld-1-console-finish`, **after** `BLD-17` S2-T1 and S2-T2 (the
contracts and the editor state hold `published` and `onColumnChange`). One task
per commit; push after every commit; scoped checks per commit.

- **T1. The dependency and the module (X1, X2, X3, X8).** `bun add yaml@2.9.1`,
  the lockfile, `src/lib/pipeline-text.ts` and its tests.
  *Check:* unit tests: the text of a pipeline of one input and one transform
  step; X2's example compared with the whole expected text; one test per step
  kind (`transform`, `sql`, `join`, `aggregate` with a having, `filter`) read
  back equal; a SQL step with several lines, quotes, a `:` and a `#`, a
  trailing space and no final line break reads back character for character;
  a description of several lines; no steps (plain copy); a step of an unknown
  kind kept as stored; `published` and `onColumnChange` round-trip; a `batch`
  and each incremental strategy round-trip with only their keys; a target lag
  in minutes, `downstream`, and none; write then read and read then write are
  stable. Problems, each with its path: not YAML (with the line); two
  documents; an alias; `version: 2`; no `inputs`; `steps` not a list; a step
  with no `name`; a `sql` step with no `sql`; `joinType: cross`;
  `onColumnChange: maybe`; a `cursor` under `batch`; an unknown top-level key;
  an unknown key inside an input.
- **T2. The Text tab (X4, X5).**
  *Check:* page tests: the tab shows the text of the state; an edit and Apply
  changes the rail and the Build pane; Discard restores; a text with a problem
  lists it and replaces nothing; Save is not offered while an edit is not
  applied and the page says why; on Edit a different `name` is refused and a
  different `targetLag` is refused; on Create the name and target lag are
  taken and the create body carries `targetLag`, `published` and
  `onColumnChange`; Apply of an incremental text sets the settings tab's
  fields; Copy puts the text on the clipboard; D17a's sentence appears after
  applying changed steps to a pipeline that reads as someone else; a pipeline
  with a connector and a text of two inputs is flagged as the page flags it.
- **T3. The read view (X6).**
  *Check:* the pipeline page's test: the panel shows the text form of a
  two-input pipeline with a SQL step and a published step, and Copy.
- **T4. Words.** Comments say why (principle 1). The feature page is the
  planner's (closeout commit).

Verification before handoff, on the head commit:

```bash
bun run typecheck && bun run lint && bun run test
python3 ops/lint/check_bare_iceberg_count.py && python3 ops/lint/check_intra_package_imports.py
git status
```

How the tab looks in a browser is the developer's to state: seen, in which
theme, or *not verified*.

## 5. Out of scope

- A pipeline kept in a Git repository; a file upload; an API route that takes
  the text.
- The connector, triggers, extra upstreams, owner, retries and who it reads as
  in the text (X2).
- YAML highlighting in the editor.

## 6. Handoff

### T1 to T3 — feat/bld-1-console-finish

Developer: Opus developer session (console UI, `AGENTS.md` 2026-11-04), on
the branch shared with `BLD-17` S2, after S2-T1 to S2-T6. T4 (words, the
feature page) is the planner's; `docs/core/` is not touched.

Commits, one task each:

- `ee5e4005b` T1 the pipeline as YAML text, written and read in one module
- `fc501ae4d` T2 the editor's Text tab
- `ad82aca22` T3 the pipeline page shows the stored definition as text

Dependency: `bun add yaml@2.9.1`. `package.json` gains `"yaml": "2.9.1"`;
`bun.lock` changes by the one line in the root's dependency list (the
package entry was already there). No dependency check was run locally;
CI's is the judge. *Not verified on CI.*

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

Choices made inside the plan's decisions, for the reviewer to check:

- T1: X2's example (comments left out) is pinned byte for byte, both ways.
  `"on"` and an `operator` value are written double-quoted (a YAML 1.1
  reader reads a bare `on` as true and `=` as a value token), and so is
  `schedule`. A filter's `match` and an aggregate's `havingMatch` that the
  editor holds as `""` (absent when stored) are written absent. A number
  where text is needed (`value: 100`) is refused with "put it in quotes".
  A step of a known kind whose fields are not that kind's shape
  (`knownStep` is null) is written as stored; reading it back is then
  refused by the shape check, as the API would refuse the step.
- T1: a target lag whose kind the console does not know has no form in the
  text and is written as none; `sameTargetLag` compares the written forms,
  so such a pipeline's text is not refused on Edit for it.
- T2: X2 says `schedule: ""` is manual only; the page's picker stores
  manual as `manual` and requires a non-empty schedule, so Apply turns `""`
  into `manual` (`parseSchedule` reads both the same). The text of a page
  set to On demand only writes `schedule: "manual"`.
- T2: applied items get new ids counted on from the state's own `seq`
  (`editorStateFrom`'s new `startSeq`), so an applied step never shows an
  old item's preview or refusal. The schedule picker is remounted after
  Apply, because it keeps its own preset-or-custom mode.
- T2: Apply and Discard are enabled only while the text differs from the
  page's text. Save is not offered while it does, with the blocker
  "Text: apply or discard the text." leading to the tab.
- T3: `storedPipelineValues` reads a stored pipeline the way the editor
  opens one, so the read view and the Text tab write the same text for an
  unchanged pipeline.

*Not verified:*

- How the Text tab looks: *not verified in a browser* (no page opened, in
  either theme). Copy, Download (`saveBlob`), Apply, Discard and the
  problem list are proved by component tests only; Download's file was not
  opened.

## 7. Review

### Round 1 — planner review, 2026-11-29, at `3210b923c`

Re-ran on a fresh detached worktree of `3210b923c` (`bun install
--frozen-lockfile`): `bun run typecheck` clean; `bun run lint` 0 errors,
13 warnings (none in a file this branch touches); `bun run test` 5,611 pass,
1 skip, 1 fail. The failure is `query-studio-download.test.tsx` ("ticks every
second while the run is in flight", `jest is not defined`), which the
developer reports failing on `origin/main` too and which this branch does not
touch; the local `bun` is 1.4.2 against the pinned 1.3.12, so CI (pinned) is
the word on it. Not checked in a browser by the reviewer either.

Read against X1–X8: one pure module; aliases, anchors and tags refused before
`toJS` (so an alias is never expanded) and `maxAliasCount: 0` as a second
guard; one document only; unknown and inapplicable keys refused with paths and
lines; every step kind round-trips; Apply replaces nothing on a problem; Save
waits for Apply or Discard; on Edit a different name or target lag is refused;
the create body carries `targetLag`, `published` and `onColumnChange`.

No `BLOCKER`, no `SHOULD-FIX`. Accepted deviation, recorded here so the plan
matches the code: the schedule picker stores "manual only" as `manual`, so the
text writes `schedule: "manual"` and Apply reads both `""` and `manual` as
manual only (X2 said `""`).
