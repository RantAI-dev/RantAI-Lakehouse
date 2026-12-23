# More load modes

| | |
| --- | --- |
| Module | Data (Sources) |
| Backlog | `SRC-10` |
| Spec | `docs/core/specs/src-10.md`. This page follows it row by row; anything the spec does not say is under "Beyond the spec". The spec has no *(proposed)* numbers |
| Plan | `docs/superpowers/plans/2026-10-12-src-10-load-modes.md` |

Priority and status are in [BACKLOG.md](../BACKLOG.md). Decisions signed
2026-10-12.

## Problem

From the spec: loads either append or replace; there is no way to keep one
current row per key, or a history of changes. Checked in the code and by
measurement on 2026-10-12:

- The spec's "Today" is out of date by one mode. A table can be loaded with
  `replace`, `append` or `incremental` (new rows by a cursor column, SQL
  sources only). Three of Airbyte's five modes exist; the two with
  deduplication do not.
- No table has a key. Nothing merges.
- A run always loads every table of the connector. One table cannot be
  refreshed or cleared by itself.
- Measured, not assumed (`docs/plans/SRC-10-RESULT.md`): the loader can merge
  into an Iceberg table on a key, keeping one current row per key. It cannot
  keep history by itself: the "valid from / valid to" strategy is refused for
  Iceberg tables by the loader version this product ships, so history has to
  be built on top of the merge it does have. And a batch that holds the
  same key twice makes the merge fail, so duplicates must be removed before
  loading.

## What the user can do when this is done

One row per row of the spec's Target table.

| Spec row | Spec target | What the user can do |
| --- | --- | --- |
| Sync modes | All five Airbyte modes, chosen per table | 1. Choose, per table, one of five modes: replace, append, replace and deduplicate, incremental, incremental and deduplicate. |
| Deduplicate on primary key (SCD type 1) | Merge on a declared or detected primary key with a cursor column | 2. Keep one current row per key. The key is read from the source for a SQL table and can be changed; for other sources the user names it. When a key appears more than once in a load, the row with the highest cursor value wins. |
| History (SCD type 2) | Valid-from, valid-to and current-flag columns, as Databricks | 3. Choose a sixth mode, "history": every version of a row is kept, each with the time it became valid, the time it stopped being valid, and a mark on the current one. An update at the source closes the old row and adds a new one. |
| Refresh one table, or clear it | Per table: refresh keeping or removing old rows, and clear (Airbyte refresh/clear) | 4. Refresh one table now, either on top of its rows or after removing them. 5. Clear one table: empty it and forget where its incremental load had got to. Neither touches the connector's other tables. |

## Not included

From the spec: anything not in the Target table. In particular:

- Change-capture (CDC) connectors: they already apply inserts, updates and
  deletes as they arrive (`SRC-4`).
- Removing a row from the table when it is deleted at the source. A batch
  load cannot see a deletion; measured, the loader's delete marker also fails
  on Iceberg.

## Asking the assistant

From the spec: not part of the dashboards assistant. The assistant's
`set_ingest_spec` tool sends the same table list, so the AI team reviews the
tool schema when the mode list grows.

## Decisions

Signed by the product owner on 2026-10-12 with "run it as the spec says": decision 1 follows the spec's row instead of the planner's default; decisions 2 to 8 are the defaults, which do not depart from the spec.

| # | Decision | Default | Signed |
| --- | --- | --- | --- |
| 1 | Spec "History (SCD type 2)". The loader refuses it for Iceberg tables (measured), so it is built here as our own merge: read the current row of every key in the load, close the ones that changed, add the new versions, in one commit. The planner proposed to defer it; the product owner chose the spec ("run it as the spec says", 2026-10-12). | Built in this work, as the spec says: columns `_valid_from`, `_valid_to` and `_is_current`. It ships only if the measurement of plan task 1 shows the merge is one commit and repeatable; if it does not, the developer stops and the product owner is asked again. | 2026-10-12 (the spec, not the planner's default) |
| 2 | Spec "five Airbyte modes": which sources get which. | Replace, append, replace and deduplicate: every batch source. Incremental and incremental and deduplicate: SQL sources only, as incremental is today. *Widened by `SRC-3` (decision 6 of `business-app-connectors.md`, 2026-10-19): also the objects of a business-app connector that declare a change cursor (merge on the vendor's key).* | 2026-10-12 |
| 3 | Spec "declared or detected primary key". | SQL sources: the key the source declares is offered and can be changed. Other sources: the user names the key columns. A deduplicating mode cannot be saved without a key. | 2026-10-12 |
| 4 | Spec "with a cursor column": which row wins when a key repeats in one load. | The row with the highest value of the cursor column. With no cursor column (replace and deduplicate on a source without one), the last row read. | 2026-10-12 |
| 5 | Spec "refresh keeping or removing old rows, and clear". | Refresh, keeping: load the whole table again now, by its mode's rule (a deduplicating mode merges, append adds). Refresh, removing: empty the table, then load it whole. Clear: empty the table and forget its cursor, load nothing. Each asks for confirmation; "removing" and "clear" say that the rows are gone. | 2026-10-12 |
| 6 | Beyond the spec: the key changes or disappears at the source. | `SRC-8` already makes the table wait when the primary key changes. A deduplicating table whose key column is removed waits too. | 2026-10-12 |
| 7 | Beyond the spec: who may refresh or clear. | A user with `connector:manage` on a connector of their own tenant, as for "Run now". | 2026-10-12 |
| 8 | Beyond the spec: a merge rewrites files of the Bronze table. | Kept as the loader does it. Before the mode ships, the gate proves that the query engine reads a merged table correctly (one row per key, right count). | 2026-10-12 |
| 9 | Beyond the spec, follows from decision 1: what "valid from" is, and what happens to a row that disappears from the source. | Valid from is the time of the load that first saw the version. A row that is no longer at the source stays current: a batch load cannot tell a deletion from a row it was not given. | 2026-10-12 |
| 10 | Found by the measurement of plan task 1: the loader cuts every merge into pieces of 1,000 rows and commits each piece, so a history load above 1,000 rows is several commits, and a failure between them left 1,000 keys with a closed row and no current row. | History is written by our own module in one transaction on the table: one commit, and a failure leaves nothing (measured on 3,000 rows). In this first version a history table reads its whole source on every run; it does not use a cursor. The stop conditions of decision 1 still hold for the product's real catalog, which the gate proves. | 2026-10-12 (the product owner chose this over a 1,000-row cap and over deferring) |

## Limits to tell a customer

- History keeps the time a load saw a change, not the time the change happened at the source, and a load that runs once a day sees at most one version a day.
- A row deleted at the source stays in the table, in every mode.
- Deduplication needs a key; incremental modes need a SQL source or, for a business-app connector (`SRC-3`), an object with a change cursor. Objects without one (a Workday report, a NetSuite record type with no change time, Confluence spaces) are read in full each run, and the connector page says which and why.
- A business-app vendor that reports deletes marks them in a column (`is_deleted`, or `status = deleted` for Zendesk) instead of removing the row, which the "deleted rows stay" limit above already says; a Workday report replaces the table each run, so a deleted row is gone there.

## Folders of files (`SRC-78`)

Object storage (S3-compatible) and SFTP. Plan and signed decisions D1 to D8
(2026-12-23): `docs/superpowers/plans/2026-12-22-src-78-new-files-only.md`.

A table whose name ends in `/` (typed under "Add by name") is every `.csv`
file directly in that prefix or directory, not in the folders inside it, loaded
into one table. Each row carries `_source_file` and `_source_file_fingerprint`;
a file with its own column of either name is refused. The mode **Load new and
changed files** adds, on each run, the rows of each file that is new or changed
since it was last loaded into that table (S3: `ETag` and size; SFTP:
modification time and size). Replace, replace and deduplicate, and history read
every file; "Add all rows again" is not offered for a folder.

Limits to tell a customer:

- A changed file is added again and its earlier rows stay. Find them by
  `_source_file` and the fingerprint.
- Rows of a file removed from the folder stay in the table.
- A run that stops between loading a file and recording it loads that file
  again (at-least-once).
- A run of "Load new and changed files" loads at most 1,000 files, oldest
  first; the rest wait for the next run. The other modes read the whole folder
  at once and fail, without changing the table, when it holds more than 1,000
  files or none. A folder that lists more than 100,000 entries fails. Each file
  may be at most 256 MiB.
- Changing a table from another mode to "Load new and changed files" adds
  every file below the rows already there. Use Refresh, removing rows, after
  saving.
- Each file is typed on its own against the table's columns: a later file whose
  column does not fit the type an earlier one gave the table fails the run, and
  that file and the ones after it stay unloaded until it is corrected.
- The file names, "no new or changed files" and the number of files waiting are
  written to the orchestrator's run log. The connector page's run log shows the
  attempt and its row count only.
- A Bronze table removed outside the connector keeps its record of loaded
  files. Clear the table on the connector page to load them again.

| # | Do this | Expect | Result |
| --- | --- | --- | --- |
| F1 | QA `LH-SRC-6-47` (SFTP): add a folder table in "Load new and changed files"; run; add one file of 5 rows and rewrite one; run again | First run loads all files. Second run loads 5 rows plus the rewritten file's rows; the orchestrator's run log names the 2 files | Not run |
| F2 | QA `LH-SRC-6-52` (object storage): the same on a prefix | As F1 | Not run |
| F3 | Run again with nothing changed | Succeeds with 0 rows; the orchestrator's run log says "no new or changed files" | Not run |

## Acceptance checklist

Run on a real deployment. Mark each Pass, Fail, or Not run with the reason.
Rows 1 to 4 are the spec's checklist, in its order.

| # | Do this | Expect | Result |
| --- | --- | --- | --- |
| 1 | Spec: every Target row above works as written | Rows 5 to 12 pass | Pass 2026-10-23 (product owner) |
| 2 | Spec: set a table to "incremental and deduplicate"; update a row at the source; run | One current row for that key, with the new values. Set another table to "history" and do the same: a closed row with its valid-to time and a new current row | Pass 2026-10-23 (product owner) |
| 3 | Spec: refresh one table of a connector that has two | The other table's rows and its last load time do not change | Pass 2026-10-23 (product owner) |
| 4 | Spec: as a user without `connector:manage`, change a mode, refresh, clear; and make a load fail | Refused each time; the failure shows an honest message with no source error text | Pass 2026-10-23 (product owner) |
| 5 | Open a table's mode choice on a SQL connector and on a file connector | Six modes on the first; four on the second, with the reason the other two are missing | Pass 2026-10-23 (product owner) |
| 6 | On a SQL table, open the key | The source's own key is filled in and can be changed | Pass 2026-10-23 (product owner) |
| 7 | Choose a deduplicating mode with no key | Cannot be saved; the message says why | Pass 2026-10-23 (product owner) |
| 8 | Load a table in "replace and deduplicate" from a source that holds the same key twice | One row per key: the one with the highest cursor value | Pass 2026-10-23 (product owner) |
| 9 | Refresh a table "removing old rows", then "keeping" | First: the table holds exactly the source's rows. Second: by its mode, merged or added | Pass 2026-10-23 (product owner) |
| 10 | Clear a table | It is empty; the next incremental run loads everything again | Pass 2026-10-23 (product owner) |
| 11 | Query a deduplicated table from Query Studio after two merges | One row per key and a correct count | Pass 2026-10-23 (product owner) |
| 12 | In "history" mode, run twice with nothing changed at the source, then query the table | No new rows; one current row per key; closed rows keep their times | Pass 2026-10-23 (product owner) |

**Accepted by:** product owner (held in the base) **Date:** 2026-10-23 **Build:** main 0e5498d2

Exceptions, each with an owner and a date:

- Row 8 (and row 1, which includes it): accepted as Pass, with a gap the
  product owner's run could not show. In "replace and deduplicate" the
  console offers no field for the cursor column; it shows one only for the
  two incremental modes
  (`src/features/connectors/connector-ingest-panel.tsx`, read on `main` at
  `309e1a58`). Without a cursor the load keeps the last row read for each
  key, as the mode's hint says, not the one with the highest cursor value;
  a cursor can be set only through the API. Found in the planner's
  pre-check of 2026-10-16, on a source where the last row read and the
  highest cursor differ. Owner: product owner. Date: 2026-10-23.
  Follow-up: `SRC-34`.

## After acceptance

- [ ] `PRODUCT.md` section 2 and 3 updated
- [x] `BACKLOG.md` item set to Released; follow-ups added
- [ ] `CHANGELOG.md` entry a customer can read
