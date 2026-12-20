# Publish Silver tables in open format

| | |
| --- | --- |
| Module | Build |
| Backlog | `DATA-4` |
| Kind | Feature |
| Spec | `docs/core/specs/data-4.md` (every *(proposed)* number is signed under Decisions) |
| Status | Released (accepted 2026-12-20 on gmktec `941608c17`; PR #717, #742, #761, #886) |
| Priority | P3 |
| Owner | The module's owner, in the base. Not named here (the repo is public). |
| Acceptor | Held in the base; not the Owner. |
| Plan | Built across `DATA-65` (#717), `DATA-66` (#742), and `DATA-4` (#761, ADR 0016 addendum, 2026-11-29). |
| Started | 2026-11-29 |
| Shipped | 2026-11-29 (#761) |
| Evidence | |

## Problem

Bronze is open format and Gold can be published (`DATA-1`), but Silver lives
only in ClickHouse, so an outside tool cannot read the cleaned data.

## What the user can do when this is done

1. Switch on publishing for a Silver table, as for a Gold table (`?zone=silver`), and choose its sync mode (`on_update`, `scheduled`, or `manual`, `DATA-66`).
2. See its status ("Up to date", "Out of date", "Not measured", "Never published"), history, trim summary, `_latest` companion table (`silver.<table>_latest`, `DATA-6`), and outside readers (7-day window).
3. Have it published after its pipeline succeeds (or on schedule / manually), skipped when unchanged (`DATA-10` content fingerprint), masked at copy time, and trimmed to keep 7 copies (`DATA-2`).
4. Read it from a second tool (DuckDB, PyIceberg, Spark) in the `silver` namespace through `/api/iceberg/v1` using a service identity with `iceberg:read` (ADR 0016 addendum, 2026-11-29), using the Connect dialog snippets on the Silver asset page.

## Not included

- Storing Silver in open format first.

## Asking the assistant

No; publishing is not one of the assistant's dashboard tools.

## Decisions

| # | Decision | Default | Signed |
| --- | --- | --- | --- |
| 1 | Built, before `DATA-3` | Yes | Product owner, 2026-10-14 |
| 2 | Row limit | Same as Gold, 5,000,000 by default (`GOLD_EXPORT_MAX_ROWS`); larger tables refused, not cut short | Planner, from `DATA-1` |
| 3 | Copies kept | Same as Gold (`DATA-2`, 7) | Product owner, 2026-10-14 |
| 4 | Outside-reader door (`/api/iceberg/v1`) | Serves both `gold` and `silver` namespaces, read-only, `iceberg:read` service principals only; `bronze` and all other namespaces remain refused; `outside-readers` gets `select` on `gold` and `silver` only (ADR 0016 addendum) | Product owner, 2026-11-29 |

## Limits to tell a customer

- Same limits as Gold publishing (`features/gold-publish-per-mart.md`): 5,000,000-row default cap (refused, not truncated), masking applied at copy time, 7 copies kept by trim, and `OUTSIDE_S3_ENDPOINT` + `LAKEKEEPER_OUTSIDE_READ_TOKEN_FILE` required for outside tools to read via `/api/iceberg/v1`.
- Outside reads through `/api/iceberg/v1` are counted per service identity and namespace (`silver` counts are isolated from `gold`). Reads that bypass `/api/iceberg/v1` cannot be counted.

## Acceptance checklist

| ID | Do this | Expect | Result |
| --- | --- | --- | --- |
| `DATA-4-AC1` | Switch publishing on for a Silver table; run its pipeline | Published without pressing anything; time and snapshot shown | Not run |
| `DATA-4-AC2` | (operator) Count rows from a second tool | Equals the console's row count | Not run |
| `DATA-4-AC3` | Run the pipeline with no change | Nothing new published | Not run |
| `DATA-4-AC4` | Force a failure (lower the row limit) | A failure with a reason; status does not say up to date | Not run |
| `DATA-4-AC5` | As an Analyst, look for the switch | Visible but not changeable, with an explanation | Not run |
| `DATA-4-AC6` | Switch publishing off; run a change | Nothing new published; the published table stays | Not run |

**Acceptor** (not the Owner): __________ **Date:** ______ **Build:** ______

Exceptions, each with an owner and a date:

## After acceptance

- [ ] `PRODUCT.md` section 2 and 3 updated
- [ ] `BACKLOG.md` status set to **Released**, with the PR in the PR column; follow-ups added
- [ ] `BACKLOG.md` Dates has the Shipped date
- [ ] The base row updated to match the repo (status, PR, dates, QA-case results); the Acceptor is recorded in the base
- [ ] `CHANGELOG.md` entry a customer can read
