# Data quality in depth

<!-- PR #106 review R1 SHOULD-FIX DATA-14 4 -->

| | |
| --- | --- |
| Module | Data |
| Backlog | `DATA-14` |
| Spec | `docs/core/specs/data-14.md` |
| Kind | Feature |
| Status | Released (accepted 2026-10-23; Phase 2 PR #106; QA cases 12/12 Pass, 2026-12-13) |
| Priority | P2 |
| Owner | The module's owner, in the base. Not named here (the repo is public). |
| Acceptor | Who runs the acceptance checklist; not the Owner. Held in the base. |
| Started | 2026-10-14 |
| Shipped | 2026-10-21 |
| Evidence | The Phase 2 pull request (#106) |
| Plan | `docs/superpowers/plans/2026-10-16-data-14-data-quality-in-depth.md` |

## Problem

Four ready checks run hourly and a page lists their latest results, but a
failed check tells nobody, nothing is learned from run history, and there is
no list of what is wrong now. Editing a rule even deletes its past runs.

## What the user can do

- Pick from a fuller library of ready checks — the Snowflake set — and set
  a per-table schedule, including on every load.
- See open incidents grouped by table, with each rule's run history kept.
- Let the product learn volume and freshness anomalies from history and
  open incidents when a load breaks them.
- Get alerted on a failed check through SRC-7's channels.

## Decisions

**Signed 2026-10-15** — the product owner approved every row's Default as
shown below (the *(proposed)* markers are removed; these numbers are now the
decisions). The plan builds to them; a target that cannot be met is
reported, not quietly lowered.

| # | Decision | Default | Signed |
| --- | --- | --- | --- |
| 1 | The check library in this item. | The spec's named set, all of it: null count and percent, duplicate count, row count, freshness, accepted values, min/max/average, unique count — the four existing checks fold in, no check is removed. | 2026-10-15 |
| 2 | Threshold levels. | One threshold level per check, following the spec's Target row (breaking it opens an incident); the proposed separate warning level is not built in this phase (the product owner decided on 2026-10-16 that phase 2 follows the spec). | 2026-10-15 (updated 2026-10-16) |
| 3 | Incident lifecycle. | A failure opens an incident; it is **resolved by a person**, with actor and reason recorded; the next passing run marks it stale but does not auto-resolve it. Editing a rule **keeps** its past runs — today's delete-on-edit goes away. | 2026-10-15 |
| 4 | Schedules. | Per table: on every load, or on an interval of 1 hour to 1 day (the spec's range). On-load checks run **after** the load commits and never block or fail it; a schedule change takes effect at the next tick. | 2026-10-15 |
| 5 | Anomaly detection. | Volume and freshness anomalies are learned per table from at least **14 days** of history (the spec's proposed number). Before that, the page says "not learned yet — collecting history" and detects nothing, rather than guessing. A volume anomaly is a load far under the recent median; a freshness anomaly is a load later than the learned interval allows. Alerts go through SRC-7's channels. | 2026-10-15 |
| 6 | Permissions. | Viewing needs what the Data Quality page needs; defining rules, resolving incidents and running a rule by hand need `governance:write`. Running by hand took `query:read` before (product owner 2026-11-12, `DEC-17`). Scheduled and on-load checks run as the system and are not affected. | 2026-10-15 (updated 2026-11-12) |

## Limits to tell a customer

- Anomalies need 14 days of history per table; new tables detect nothing at
  first, and the page says so.
- On-load checks never block a load; a failing check opens an incident, the
  load itself stays committed.
- Alerts need SRC-7's channels configured; without them an incident still
  opens, only nothing is sent.
- A rule is written for a table that exists and that its author may read; any
  other table is refused (`DATA-54`).
- A rule is run by hand only by a person who may read its table. A person whose
  role does not read the table is refused with the same sentence a table that is
  not there gets. A rule on a table another tenant claimed as its upload answers
  `404` "Quality rule not found", the same answer as an unknown rule, so a rule
  of another tenant cannot be told apart from a missing one. In both cases
  nothing is measured or recorded. Scheduled and on-load checks run as the system
  and are not affected. Changed 2026-11-12 (`GOV-12`), *(proposed, not yet
  signed)*.
- Editing or deleting a rule, its schedule, and resolving its incident follow
  the same rule: a person outside the tenant that owns the catalog is refused,
  and a rule or incident on a table the person's role does not read answers as
  one that does not exist. The rule list shows only the rules on tables the
  person may read; the assistant's list does too. The incident list, the
  schedule list and a rule's run history are still shown in full; narrowing
  them by role is a separate item. Changed 2026-11-13
  (`GOV-15`), *(proposed, not yet signed)*.
- On-load checks start when the orchestrator reports the finished load, not
  when the load ends: QA saw about 36 seconds on staging (`LH-DATA-14-05`). The
  upload's result page says so.
- A stale incident is one whose check has passed since it opened. It stays
  open until a person resolves it.

## Spec rows

| Spec row | Status |
| --- | --- |
| Ready checks | **Met** |
| Expectations | **Met** |
| Schedules | **Met** |
| Anomaly detection | **Partly met** (volume and freshness anomalies learned from at least 14 days and 5 loads of history; the product records loads only from deploy onward, so no table is learned yet and the page says "learning: N days and M loads so far") |
| Overview | **Met** |
| Alerts | **Met** |

## Acceptance checklist

Run on a real deployment. Mark each Pass, Fail, or Not run with the reason.
A step not performed is never Pass. Rows follow the spec's four.

| ID | Do this | Expect | Result |
| --- | --- | --- | --- |
| `DATA-14-AC1` | Add a no-nulls check on a column with nulls and run it. | The run fails and an incident opens. | Pass 2026-10-19 (product owner, QA instance of #106) |
| `DATA-14-AC2` | Load a table at 10% of its usual rows with 14+ days of history. | It is flagged as a volume anomaly. | Pass 2026-10-23 (product owner) |
| `DATA-14-AC3` | Open the quality page. | The incident is listed by table until a person resolves it; the rule's past runs survive an edit. | Pass 2026-10-19 (product owner, QA instance of #106) |
| `DATA-14-AC4` | Define a rule and resolve an incident as a user without `governance:write`; force a failure. | Refused; a failure shows an honest message (principles 2 and 4). | Pass 2026-10-23 (product owner) |
| `DATA-14-AC5` | Set a table's checks to on-every-load and load it. | Checks run after the load commits; a check failure does not fail the load. | Pass 2026-10-23 (product owner) |

**Acceptor** (not the Owner): product owner (held in the base) **Date:** 2026-10-23 **Build:** main 0e5498d2

Exceptions, each with an owner and a date: none.

## After acceptance

- [x] `PRODUCT.md` section 2 and 3 updated
- [x] `BACKLOG.md` status set to **Released**, with the PR in the PR column; follow-ups added
- [x] `BACKLOG.md` Dates has the Shipped date
- [ ] The base row updated to match the repo (status, PR, dates, QA-case results); the Acceptor is recorded in the base
- [ ] `CHANGELOG.md` entry a customer can read

## Asking the assistant

Not part of the dashboards assistant. AI work for the Data module is handed
to the AI team in [`AI-16`](ai-16.md); the assistant now reads quality
incidents and suggests checks only as drafts for review.

## Before anyone builds it

This page's decisions need the product owner's signature; the plan follows
(`AGENTS.md`).
