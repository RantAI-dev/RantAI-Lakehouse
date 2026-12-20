# Pipelines built from steps: SQL, joins and aggregations

| | |
| --- | --- |
| Module | Build |
| Backlog | `BLD-1` |
| Kind | Feature |
| Spec | `docs/core/specs/bld-1.md` |
| Status | In Acceptance |
| Priority | In `BACKLOG.md`, the one place it is kept |
| Owner | The module's owner, in the base. Not named here (the repo is public). |
| Acceptor | Held in the base; not the Owner. |
| Plan | Reads as its author: `docs/superpowers/plans/2026-10-15-bld-1-run-as-author.md` (merged). Part 1: `docs/superpowers/plans/2026-11-12-bld-1-part-1-steps-and-sql.md`. The text form, the last slice of part 1: `docs/superpowers/plans/2026-11-13-bld-1-part-1-pipeline-as-text.md`. Part 2 (`BLD-16`): `docs/superpowers/plans/2026-11-20-bld-16-joins-and-aggregations.md`. Part 3 (`BLD-17`): `docs/superpowers/plans/2026-11-20-bld-17-publish-step.md`. |
| Started | 2026-10-15 |
| Shipped | 2026-11-29 (#764, #759) |
| Evidence | PR #173 (a pipeline reads as its author); PR #481 (part 1, S1: inputs and steps, the compiler, the check at save, the run route, the assistant); PR #500 (part 1, S2: the preview of a step); PR #499 (part 1, S3: the editor in the console); PR #619 (part 2, `BLD-16`); PR #764 (part 3 S1, `BLD-17` API/orchestrator/`g7`); PR #759 (part 3 S2 console + part 1 YAML text form) |

## Problem

A pipeline built in the console reads one table and has five operations
(dedupe, filter, rename, cast, select). A filter is one comparison. There is
no join, no aggregation, no calculated column and no SQL, so most Silver and
Gold tables cannot be built in the Build module or by the assistant.

The product owner's direction (2026-11-12): the person building a pipeline
gets the freedom to write it. The page becomes an editor of steps, and SQL
comes first.

## How it works

A pipeline is a list of **inputs**, an ordered list of **steps**, and one
**output table**.

- An input is a Bronze, Silver or Gold table, given a short name.
- A step is a named table. It reads inputs and earlier steps by name. A step
  is written as SQL (one `SELECT`) or with the form (the visual operations).
- The output table is what the last step returns. A run rebuilds it, or,
  when the pipeline is incremental (`BLD-12`), appends new rows or replaces
  the partitions that changed.
- A step before the last can also be published as its own table (part 3),
  which other pipelines read like any Silver or Gold table.
- The whole pipeline can be shown, copied and pasted as one YAML text.

This is the unit Snowflake Dynamic Tables and dbt use (one `SELECT` makes one
table, tables read each other by name), with the form on top, as Databricks
Lakeflow Designer does.

## What the user can do when this is done

### Part 1: the step editor and SQL

1. Add up to 5 input tables to a pipeline, from Bronze, Silver or Gold.
2. Add steps, name them, reorder and remove them.
3. Write a step as SQL: one `SELECT` over the inputs and earlier steps, with
   joins, aggregations, `CASE`, subqueries and window functions.
4. Keep using the five existing operations as a form step.
5. Preview the first 100 rows of any input or step.
6. See a clear refusal, on the step at fault, when a step is not a single
   `SELECT`, reads a table that is not an input, or reads a table they may
   not read.
7. Ask the assistant to build the same pipeline in plain language.
8. See the pipeline as one text file, copy it, and make a pipeline from one.
9. Set a target lag on a pipeline with several inputs: it refreshes when any
   of them changes, without naming which pipelines to wait for.

### Part 2: joins and aggregations without SQL

10. Join two inputs or steps in a form: inner, left, right or full outer, on
    one or more pairs of columns.
11. Group by columns and add `count`, `count distinct`, `sum`, `avg`, `min`,
    `max`; filter on an aggregated column.
12. Filter with several conditions, joined by all or any.
13. See any form step as SQL, and switch it to a SQL step (one way).

### Part 3: reuse and output options

14. Publish a step as its own table, so other pipelines can read it.
15. Choose what a run does when the output's columns change, and run quality
    rules before the output is published.

## Not included

- Python steps and notebooks. Not decided (`DEC-1`); needs a runner that is
  isolated from the orchestrator's secrets first.
- dbt projects (`DEC-2`).
- Refreshing a published step's table incrementally: a published table is
  rebuilt on every run; only the output can be incremental (`BLD-12`,
  decision 44).
- Column lineage for a published table (table lineage is shown).
- More than one statement in a step, and statements that change data or
  tables.
- Storing a pipeline in a Git repository.

## Asking the assistant

Yes, in every part. "Join orders and customers on customer_id, total amount per
country, write it to silver.sales_by_country." The assistant's
`create_pipeline` takes inputs and steps: SQL steps (part 1), join, aggregate
and filter form steps (part 2), published steps and the column choice
(part 3); `draft_quality_rule` can mark a rule as one that stops publishing.
The AI team reviews that part.

## Decisions

| # | Decision | Default | Signed |
| --- | --- | --- | --- |
| 1 | Scope | Joins, basic aggregations and a free SQL step | Product owner, 2026-10-14 |
| 2 | Who may use the SQL step | Anyone with `pipeline:write` | Product owner, 2026-10-14 |
| 3 | Who the pipeline reads as | Its author: every read goes through the author's masking and row filters, when saved and when run | Product owner, 2026-10-14 |
| 4 | Inputs per pipeline | 5 | Product owner, 2026-10-14 |
| 5 | Preview rows | 100 | Product owner, 2026-10-14 |
| 6 | Assistant | Same part as the feature it covers | Product owner, 2026-10-14 |
| 7 | Shape of the page | An editor of named steps; a step is SQL or a form; SQL is built first | Product owner, 2026-11-12 |
| 8 | Refresh | The user does not choose how the output is refreshed; no Replace, Append or Merge choice on the page. **Superseded by `BLD-12` (#715):** the page offers a full rebuild or an incremental append or partition replace | Product owner, 2026-11-12 |
| 9 | Order between pipelines | Derived from the inputs; the user does not name pipelines to wait for | Product owner, 2026-11-12 |
| 10 | The pipeline as text | A text form of the whole pipeline, in part 1 | Product owner, 2026-11-12 |
| 11 | Publishing a step as a table | Later (part 3) | Product owner, 2026-11-12 |
| 12 | Window functions in a SQL step | Allowed. It is still one `SELECT` through the same access rewrite. Replaces "no window functions" of 2026-10-14 | Product owner, 2026-11-12 |
| 13 | Who a preview reads as | The person looking, never the author, so an editor sees no row the author can see and they cannot | Product owner, 2026-11-12 |
| 14 | Who the pipeline reads as after someone else edits it | When someone other than the author changes the inputs or the steps, the pipeline reads as that person from then on. Closes `SEC-71` | Product owner, 2026-11-12 |
| 15 | Steps per pipeline | 20 | Product owner, 2026-11-12 |
| 16 | Length of a SQL step | 20,000 characters, the limit a dashboard's SQL source has | Product owner, 2026-11-12 |
| 17 | Time limit of a preview | 30 seconds | Product owner, 2026-11-12 |
| 18 | Kind and incremental column | Removed from the page. Nothing reads them today; every run rebuilds the output (`BLD-12`). **Superseded by `BLD-12` (#715):** Kind, strategy, cursor column, partition granularity and lookback are back on the page and are read by every run | Product owner, 2026-11-12 |
| 19 | Form step kinds (part 2) | `join`, `aggregate` and `filter`, beside the five-operation step and SQL; a filter is its own kind | Planner default (`BLD-16` J1); built on the owner's order of 2026-11-20 |
| 20 | Join | Inner, left, right or full outer; 1 to 10 pairs of equal columns; 1 to 300 output columns; a step may join itself | Planner default (J2, J3); owner's order of 2026-11-20 |
| 21 | Outer join's missing side | `NULL` on the missing side, the same as a SQL step. The earlier `0`/empty-text wording was stale (`BLD-34`, QA `LH-BLD-1-15`) | Planner default (J3, F3); owner's order of 2026-11-20; corrected 2026-12-20 |
| 22 | Aggregate | 0 to 20 group-by columns and 0 to 50 measures, at least one; `count`, `count distinct`, `sum`, `avg`, `min`, `max`; no group-by gives one row | Planner default (J2, J4); owner's order of 2026-11-20 |
| 23 | Filter on an aggregate (having) | 0 to 20 conditions on a group column or a measure, all or any; a value compared with a count, sum or average must be a number | Planner default (J4); owner's order of 2026-11-20 |
| 24 | Filter | 1 to 20 conditions, all or any (not nested); `= != < > <= >=`; a value of at most 1,000 characters | Planner default (J2, J5); owner's order of 2026-11-20 |
| 25 | A form step as SQL | Shown as SQL over the step names, before the access rewrite; "Switch to SQL step" is one way and asks first | Planner default (J6); owner's order of 2026-11-20 |
| 26 | Columns a form reads | Only names of letters, digits and underscores; others need a SQL step | Planner default (J9, J10); owner's order of 2026-11-20 |
| 27 | Assistant, part 2 | `create_pipeline` writes form steps when they say what was asked, SQL steps otherwise, and lists a join's output columns | Planner default (J8); owner's order of 2026-11-20 |
| 28 | Which steps can be published (part 3) | Any step but the last; at most 5 per pipeline, each to one table | Planner default (`BLD-17` P1); owner's authorisation of 2026-11-29 |
| 29 | Layer and name of a published table | Silver or Gold, never Bronze; the editor proposes the output's zone and `<output>_<step>` (48 characters at most); the user may change both | Planner default (P2); owner's authorisation of 2026-11-29 |
| 30 | Name rules for a published table | The output's name rule. Refused when it is the pipeline's own output, an input, another published table of the pipeline, or a table any other pipeline writes | Planner default (P3); owner's authorisation of 2026-11-29 |
| 31 | Who may read a published table | Like any new Silver or Gold table: no automatic grant. It is computed as the author, so the author's masking carries into it | Planner default (P4); owner's authorisation of 2026-11-29 |
| 32 | How a published table is built | The pipeline up to that step, as its own statement, through the same access rewrite; the step's work runs twice per run | Planner default (P5); owner's authorisation of 2026-11-29 |
| 33 | All or nothing | Every table of a run is staged, checked once, then made live, output first. If any check fails, no table of the run is published. A crash between two tables can leave one new and one old | Planner default (P6); owner's authorisation of 2026-11-29 |
| 34 | Unpublishing or deleting | The table stays as it was and stops being refreshed; deleting the pipeline leaves it too | Planner default (P7); owner's authorisation of 2026-11-29 |
| 35 | Lineage and order | A published table is an output of its pipeline for table lineage, target lag, the re-upload chain and the quality follow-up. No column lineage yet | Planner default (P8); owner's authorisation of 2026-11-29 |
| 36 | When the columns change | Stop the run (any change), Allow new columns (added is fine; removed or retyped stops), or Take the new columns (the old behaviour). Name and exact type; order ignored; a first run never stops | Planner default (P9); owner's authorisation of 2026-11-29 |
| 37 | Default column choice | Existing pipelines: Take the new columns. New ones (console, text, assistant): Allow new columns | Planner default (P10); owner's authorisation of 2026-11-29 |
| 38 | Which quality rules block | A rule marked "Stop pipelines from publishing this table when this check fails" (off by default, `governance:write`). Only a failed verdict blocks; a warning does not | Planner default (P11); owner's authorisation of 2026-11-29 |
| 39 | A blocking rule that cannot be checked | Stops the publish. A rule whose threshold cannot be read, or on a Bronze table, cannot be marked blocking | Planner default (P12); owner's authorisation of 2026-11-29 |
| 40 | What the user sees | The run fails with one sentence naming the table and why (the columns, or the rule with its value and threshold); each table keeps its last version; the verdict is in the rule's history and opens an incident; the failed-run alert fires | Planner default (P13); owner's authorisation of 2026-11-29 |
| 41 | A run that is not published | A failed run, not retried | Planner default (P14); owner's authorisation of 2026-11-29 |
| 42 | Assistant, part 3 | `create_pipeline` takes `published` and `onColumnChange`; `draft_quality_rule` takes `blocksPublish` | Planner default (P15); owner's authorisation of 2026-11-29 |
| 43 | Rules on an incremental output | Under append or partition replace a blocking rule checks the rows the run adds or replaces, not the whole table; a run that adds nothing checks no rule on that table | Planner default (P16); owner's authorisation of 2026-11-29 |
| 44 | Published tables and incremental settings, Iceberg sync | A published table is always rebuilt; each table a run publishes asks for its Iceberg sync (`DATA-66`), and a run that publishes nothing asks for none | Planner default (P17); owner's authorisation of 2026-11-29 |
| 45 | Column choice and the incremental fallback | The column check runs first; `BLD-12`'s rebuild on a changed schema runs only when the choice allows the change | Planner default (P18); owner's authorisation of 2026-11-29 |
| 46 | Format of the text form (capability 8) | YAML, one document, `version: 1`; aliases and tags refused | Planner default (text X1, X3); owner's authorisation of 2026-11-29 |
| 47 | What the text holds | Name, description, inputs, every step kind, published steps, output with its column choice, materialization, schedule, target lag | Planner default (X2); owner's authorisation of 2026-11-29 |
| 48 | What the text leaves out | The connector, the trigger switches, extra upstreams, who it reads as, status, owner and retries: they belong to one installation or are not on the editor | Planner default (X2); owner's authorisation of 2026-11-29 |
| 49 | Where the text is | A Text tab in the editor (Copy, Download, Apply, Discard) and the read view's "Stored definition" panel; nothing changes until Apply, and Save waits for Apply or Discard | Planner default (X4, X6); owner's authorisation of 2026-11-29 |
| 50 | A text on a saved pipeline | Keeps the pipeline's name; a different target lag is refused (it is set on the pipeline page) | Planner default (X4); owner's authorisation of 2026-11-29 |
| 51 | Making a pipeline from a text | Create pipeline, Text tab, paste, Apply, Save; no file upload, no API route that takes YAML | Planner default (X5, X7); owner's authorisation of 2026-11-29 |

## Limits to tell a customer

- At most 5 input tables and 20 steps per pipeline.
- A SQL step is one `SELECT`. It cannot change data or tables, and it reads
  only the pipeline's inputs and earlier steps.
- A form step (join, aggregate, filter) reads only columns whose names are
  letters, digits and underscores (`BLD-16`). A column with another name — a
  space, a dot, a non-ASCII letter — is left out of the pickers and needs a
  SQL step.
- An outer join's missing side is `NULL`, the same as a SQL step's join
  (`BLD-34`, QA `LH-BLD-1-15`; the earlier `0`/empty-text wording was stale).
- A column a form step names that does not exist is found by the preview or
  the run, not by the save (`BLD-16`, F4): the save checks tables, not
  columns.
- "Switch to SQL step" cannot be undone, except by restoring an earlier
  version of the pipeline (`BLD-16`, J6). The editor says so before it does
  it.
- Under **Take the new columns** (every pipeline made before part 3) a run
  gives the output the columns of the last step, so a dashboard that reads a
  column the pipeline no longer returns breaks. Under Stop the run or Allow
  new columns, that run fails instead and the table keeps its last version.
- A published table is rebuilt on every run, even when the output is
  incremental, and its step's work runs twice (once for its table, once
  inside the output).
- Turning publishing off, removing the step or deleting the pipeline leaves
  the published table as it was; nothing refreshes it any more.
- The tables of one run are made live one after another. A crash between two
  of them can leave one new and another old.
- On an incremental output, a rule that stops publishing checks only the
  rows the run adds or replaces. A rule on the table's size (`rows >= N`)
  means something only on a full rebuild.
- Only pipeline runs consult "stop pipelines from publishing"; an upload or
  a connector load into the same table does not.
- A published table has table lineage but no column lineage yet.
- The text form leaves out the connector, the trigger switches, extra
  upstreams, who it reads as, the owner and retries (decision 48). A text
  pasted into another installation needs those set again on the page.
- A `cast` or `rename` in a step with no `select` now applies to every column
  (`BLD-11`, decision D11): a cast changes that column's type in place, and a
  renamed column loses its old name and moves to the end of the table. A
  pipeline already saved with such a step therefore produces a different
  table on its next run — a chart or a downstream pipeline reading the old
  name or type can break. A rename onto another name the same step already
  emits is refused when the pipeline is saved.
- A pipeline reads as its author: a column masked for the author is masked
  in the output table too.
- A preview shows what the person looking may see. It can differ from what
  the pipeline writes when that person is not the author.
- Changing the inputs or steps of someone else's pipeline makes it read as you from then on. An administrator who does this makes the output unmasked; the editor says so before saving.
- The editor, including part 2's forms, part 3's controls and the Text tab, has not been checked in a browser by the product owner yet, nor against a running API; the acceptance checklist below is that check.
- No Python.

## Acceptance checklist

Parts 1, 2 and 3: one checklist for all of `BLD-1`. Run on a running console
by the product owner. A step not performed is never a pass.

| ID | Do this | Expect | Result |
| --- | --- | --- | --- |
| `BLD-1-AC1` | Add two Bronze inputs, write a SQL step that joins them and sums by a column, write a Silver table, run it | Row count and totals equal the same query in Query Studio | Not run |
| `BLD-1-AC2` | In a SQL step, use a left join where some rows have no match | Unmatched rows are kept, with `NULL` on the missing side | Not run |
| `BLD-1-AC3` | Preview an input, then a step | First 100 rows, or fewer, with column names and types | Not run |
| `BLD-1-AC4` | Save a SQL step containing `DROP TABLE` or `INSERT` | Refused when saved, on that step, with a clear message | Not run |
| `BLD-1-AC5` | Save a SQL step that reads a table that is not an input | Refused, on that step, saying to add the table as an input | Not run |
| `BLD-1-AC6` | As an author for whom column C of table T is masked, run a pipeline that copies C | C is masked in the output table | Not run |
| `BLD-1-AC7` | Save a pipeline reading T, then add a masking policy on a column it copies, then run it | The new run's output has the column masked | Not run |
| `BLD-1-AC8` | As a user who may not read table T, add T as an input and save | Refused with an honest message | Not run |
| `BLD-1-AC9` | Open a pipeline made before this change | It opens in the editor as one input and one form step, and runs as before | Not run |
| `BLD-1-AC10` | Ask the assistant for the pipeline of AC1 | The same pipeline is created as a draft | Not run |
| `BLD-1-AC11` | As a user without `pipeline:write`, try to create a pipeline and to preview a step | Both refused with an honest message | Not run |
| `BLD-1-AC12` | Give a pipeline with two inputs a target lag; change the second input | The pipeline runs again within the lag | Not run |
| `BLD-1-AC13` | Copy the text form of a pipeline that has a join, an aggregate, a SQL step, a published step, an incremental output and a target lag; make a new pipeline from it under another name and another output table | The new pipeline has the same inputs, steps, published steps (with their new names), output settings, column choice, materialization, schedule and target lag | Not run |
| `BLD-1-AC14` | Pause the pipeline | It stops running; the output table stays | Not run |
| `BLD-1-AC15` | A left join form of two inputs where some rows have no match; run | Row count equals the same query in Query Studio; unmatched rows have `NULL` on the right side | Not run |
| `BLD-1-AC16` | An aggregate form with all six functions and a having; run | Output equals the step's "Show as SQL" text run in Query Studio | Not run |
| `BLD-1-AC17` | A filter form with two conditions, once all, once any | Row counts equal the same `WHERE … AND` and `WHERE … OR` in Query Studio | Not run |
| `BLD-1-AC18` | Switch a form step to SQL and run | Output equals the run before the switch; the step cannot be turned back | Not run |
| `BLD-1-AC19` | As an author for whom column C is masked, join C through a form step; then preview as an editor who sees C unmasked | C is masked in the output; the editor's preview shows it unmasked | Not run |
| `BLD-1-AC20` | Ask the assistant for AC15's join and a sum by a column with a having | A draft with join and aggregate form steps is created | Not run |
| `BLD-1-AC21` | Save a form step naming a column that does not exist | Saving works; the preview shows the engine's error on that step | Not run |
| `BLD-1-AC22` | Publish a step of a two-input pipeline to Silver and run; make a second pipeline that reads that table and run it | Both runs succeed; the second's rows equal the step's preview | Not run |
| `BLD-1-AC23` | Open the published table in the catalog and in table lineage | It is listed, with an edge from each input of its pipeline | Not run |
| `BLD-1-AC24` | As an author for whom column C is masked, publish a step that copies C | C is masked in the published table | Not run |
| `BLD-1-AC25` | Choose Stop the run; remove a column from the last step; run | The run fails naming the column; the table and the dashboards on it keep working | Not run |
| `BLD-1-AC26` | Choose Allow new columns; add a column and run; then remove one and run | The first run publishes; the second fails naming the column | Not run |
| `BLD-1-AC27` | Mark a rule on the output as stopping pipelines from publishing, with a threshold the data fails; run | The run fails naming the rule; the table keeps its last rows; the rule's history shows a failed run by the pipeline | Not run |
| `BLD-1-AC28` | Run a pipeline made before part 3 after a change to its columns | It still runs and takes the new columns | Not run |
| `BLD-1-AC29` | Ask the assistant for AC22's pipeline with the step published | The draft has the published step | Not run |
| `BLD-1-AC30` | On an incremental (append) pipeline with a blocking rule, run once with new rows that pass and once with new rows that fail | The first run appends; the second fails naming the rule and appends nothing | Not run |

**Acceptor** (not the Owner): __________ **Date:** ______ **Build:** ______

Exceptions, each with an owner and a date:

## After acceptance

- [ ] `PRODUCT.md` section 2 and 3 updated
- [ ] `BACKLOG.md` status set to **Released**, with the PR in the PR column; follow-ups added
- [ ] `BACKLOG.md` Dates has the Shipped date
- [ ] The base row updated to match the repo (status, PR, dates, QA-case results); the Acceptor is recorded in the base
- [ ] `CHANGELOG.md` entry a customer can read
