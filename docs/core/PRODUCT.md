# RantAI Lakehouse — Product

The one product document. Read this to know what the product is, what it
has, what it lacks, and what comes next.

Last updated 2026-10-07, against commit `ee0251e`. Vision confirmed with the
product owner on 2026-10-02. Statuses come from reading the repository, not
from testing a running system; anything unconfirmed says *Not verified*.

On 2026-10-07 the Dashboards, Data and Query Studio rows were re-graded
under the product owner's strict rule: **Have** means we match or beat the
best competitor; anything less is **Partial**. The full matrices (148 BI
rows, 69 Data rows, 29 Query Studio rows) are in
`reference/competitive-comparison.md`; every task they produced has a spec
with target numbers in [`specs/`](specs/).

---

## 1. What it is and who it is for

**RantAI Lakehouse is a lakehouse with business intelligence built in, and
an agentic-first way of working.** One product where a company would
otherwise buy a data platform and a separate BI tool.

### Why someone buys it

1. **A capable lakehouse.** Load data from their systems, store it in open
   tables, transform it, query it fast, control who sees what.
2. **BI included.** Dashboards, charts, sharing, embedding and alerts are
   part of the product. No separate Tableau or Power BI licence.
3. **Easy, because it is agentic-first.** A user asks the assistant to
   answer a question, build a chart or run a pipeline, and it does the work
   with the same tools the console has. Risky actions wait for a person's
   approval.

Running on the customer's own servers is an option that matters to some
buyers. It is not the main reason to buy.

### Who it is for

Companies that would otherwise use Snowflake, Databricks or Microsoft
Fabric together with a BI tool, and want one simpler product. The aim is
that such a company could replace that setup with ours.

Mid-sized workloads first. The product runs on one server today; modest
multi-server operation is a goal (section 5).

### What we measure ourselves against

| Purchase we replace | Competitors |
| --- | --- |
| Data platform | Snowflake, Databricks, Microsoft Fabric |
| BI tool | Tableau, Power BI, Metabase |

### What "agentic-first" means here

A working rule, not a hard gate: most things a user can do by clicking, they
should also be able to do by asking the assistant. When a feature is built,
we decide whether the assistant gets a tool for it, and say so if not.
Destructive actions always go through approval.

AI can use an external model provider or a self-hosted one. Scheduled
"digital employees" are parked.

### Business

Open source under AGPL-3.0. An enterprise edition is planned later; a hosted
cloud version is possible in future. Neither exists today.

### Stage

Version 0.2.0, built by the release pipeline on 2026-11-04 and waiting as a
draft for the product owner to publish it (`docs/plans/REL-2-RESULT.md`).
Version 0.2.1 (the fixes for blockers 7 and 8, and the console cleanup) is
tagged and waits for the owner's approval of the release job (2026-11-04).
Still in heavy development, built by one product owner working with AI agents
(`AGENTS.md`).

---

## 2. What is in it

The modules are the groups in the console's navigation
(`src/components/app-shell/nav-config.ts`).

| Module | What a user does there | State |
| --- | --- | --- |
| **Home** | Starts work: ask, instruct, see what needs attention | Built |
| **History (Ask AI)** | Returns to past conversations with the assistant, which answers questions and performs actions; a conversation starts on Home (PR #68) | Built; needs a model endpoint |
| **Dashboards** | Builds and views dashboards; filters, drills, shares, embeds | Built; the base (create, browse, every chart kind, threshold alerts, viewer access, phone width) accepted by the product owner 2026-11-21 (`BI-56`, `features/dashboards-basics.md`); behind Metabase on filters, calculations, formatting and delivery (BI matrix: 39 have, 39 partial, 68 missing) |
| **Data** | Browses the catalog and assets; registers sources; uploads a file; switches a Gold table's open-format publishing on or off from its page | Built; publishing (PR #64) and file upload (PR #71) are merged but not yet accepted |
| **Query Studio** | Writes SQL or asks in plain language; saves queries; downloads results; explains a query in plain words and, for a failed ClickHouse query, proposes a fix as a diff to accept or reject | Built; in the Data menu today. A main module of its own, shared by BI and the lakehouse (product owner, 2026-10-07). Matrix: 4 have, 11 partial, 11 missing |
| **Build** | Creates, schedules and operates pipelines | Built |
| **Governance** | Sets policies, classifies and masks data, checks quality, views lineage, approves AI actions | Built; policies and lineage are partial |
| **Monitoring** | Checks health, alerts, audit log, workloads, services, capacity, table maintenance, ingestion | Built; some pages partial |
| **Intelligence** | Digital employees and their runs | Parked; shown as "Soon" |
| **Administration** | Manages users, roles, tenants, service identities, sign-in | Built |

"Built" means the page exists and is backed by the real API. It does not
mean accepted: most features are not yet accepted by the product owner,
and the ones that are say so with their date. That is the first blocker
in section 4.

### Coverage against competitors

The capabilities a buyer coming from a competitor would expect, and where we
stand. This table is the source for the backlog.

**Ours:** Have, Partial, Missing, Not verified.
**Competitors** is desk research (sources in
`reference/competitive-comparison.md` and at the end of this file), not
hands-on testing.

#### Getting data in

| Capability | Ours | Competitors | Gap |
| --- | --- | --- | --- |
| Connect to common databases | **Have.** PostgreSQL, MySQL, SQL Server, MongoDB and Oracle load end to end (gate `ops/g6`; Oracle full and incremental with chosen columns over native network encryption, `SRC-4`). "Test connection" really connects for PostgreSQL, MySQL, SQL Server, Oracle, REST and S3 storage; other types say unsupported | Yes, all three | MariaDB as its own type, Teradata (`SRC-35`) |
| Files and APIs | **Have.** CSV files and REST sources (gate `ops/g6`). Adapters for SFTP, Google Sheets and Oracle exist; *Not verified* end to end | Yes | Verify the three |
| Business-app connectors (CRM, ads, support tools) | **Partial.** Eight of Databricks' ten generally available ones are supported and gate-tested against mock vendors (`ops/g6`, job `g6-saas`): Salesforce, ServiceNow, Google Analytics 4, HubSpot, Zendesk, Confluence, Dynamics 365, SharePoint; each with browser or key sign-in, object and column choice, incremental loads where the vendor has a change filter, and schema-change handling. *Not verified* on any real vendor account. Workday Reports and NetSuite are built and listed unsupported. Merged (#216) and accepted by the product owner on 2026-11-02 | Yes: Databricks has 10 generally available plus about 45 in beta; Airbyte 602 | Real-account test of all ten (`SRC-27`), the second wave of about 45 (`SRC-26`) |
| Live change capture | **Have.** PostgreSQL, MySQL, SQL Server, Oracle and MongoDB, one Debezium connector each on Kafka Connect, each gate-tested (`ops/g4`: `g4-cdc`, `g4-mysql`, `g4-mssql`, `g4-mongo`, `g4-oracle`; every change in Bronze within 120 s). Current-row and history modes, pause and resume, per-table lag with a lag alert, and setup checks in the connection test. Accepted 2026-11-01 (`SRC-4`, PR #264). Limits on the feature page `features/databases-and-change-capture.md`: Oracle has no certificate checking and reads its setup checks unencrypted (signed exception), its NUMBER columns arrive as text | Yes: PostgreSQL, MySQL, SQL Server, Oracle; MongoDB at Airbyte | MariaDB (`SRC-36`), Oracle over TCPS with certificate checking (`SRC-37`) |
| Message queues | **Partial.** Kafka loads into tables; no processing over streams | Yes, with stream processing | Stream processing |
| Upload a file from the console | **Have.** CSV, TSV, Excel, Parquet, JSON, JSON Lines, Avro, gzip and zip; up to 10 files into one table, 2 GB per upload (one load at a time measured, `docs/plans/DATA-17-RESULT.md`), and guessed, editable column types. Merged (#76, #186) and accepted by the product owner on 2026-11-02 (`DATA-17`, `DATA-18`) | Yes: Databricks 10 files up to 2 GB with types; Snowflake 250 files of 250 MB | Loads of 2 GB at the same time unmeasured (`DATA-33`) Uploaded files can be grouped in folders on the Uploaded files tab, a grouping only, with search across folders (`DATA-35`, released 2026-10-29). |

#### Storing data

| Capability | Ours | Competitors | Gap |
| --- | --- | --- | --- |
| Open table format | **Partial.** Raw data is Iceberg. Curated (Gold) data is in the engine's own format; an Iceberg copy is kept automatically for tables switched on (merged, not yet accepted) | Yes; most keep one open copy as the source of truth | Open-first storage, later |
| Query a table as it was at an earlier time | **Partial.** A version picker exists (PR #71); no test yet proves masking applies to past versions | Yes (Snowflake Time Travel and equivalents) | Prove it safe (`DATA-16`) |
| Instant copies of a table for testing | **Missing** | Yes (zero-copy clone, branching) | Yes |
| Share data with another organisation | **Missing** | Yes (built-in sharing) | Yes |
| Retention and cleanup of old versions | **Missing** for raw tables; small-file cleanup is optional | Yes, automatic | Yes |

#### Transforming data

| Capability | Ours | Competitors | Gap |
| --- | --- | --- | --- |
| Pipelines with schedules, dependencies, retries, alerts, version history | **Have**. A pipeline reads Bronze (Iceberg) tables since `BLD-3` (PR #155), proven by gate `g7` in CI | Yes | — |
| Transformations authored in the console | **Partial.** Five operations: dedupe, filter, rename, cast, select. Joins and aggregations are written as SQL outside the builder | Yes: full SQL, visual and code | Richer transformations |
| Tables that refresh themselves when their inputs change | **Partial.** A pipeline keeps its table within a target lag (`BLD-2`, #194, merged, not accepted); dashboards do not refresh themselves yet | Yes (Dynamic Tables, materialized views) | Accept `BLD-2`; near real-time end to end (`DATA-44`) |
| Notebooks, Python, Spark | **Missing** | Yes, all three | Large; decide if wanted |
| Works with dbt | **Missing** | Yes | Decide if wanted |

#### Querying

| Capability | Ours | Competitors | Gap |
| --- | --- | --- | --- |
| SQL editor, saved queries, result download | **Partial.** The schema browser and autocomplete list the tables the catalog shows, with their columns; several statements per tab, each with its own result tab; up to 64,000 rows or 10 MB shown, with filters and column statistics; a full download of up to 5 GB as CSV, TSV, Excel or Parquet, on ClickHouse only; saved queries in folders, shared at three levels, with 15 versions and a 30-day trash; a History page of your own runs for 14 days; `{{name}}` parameters. Not yet: a dashboard cannot drive a query's parameters; a Trino tab has no estimate and no download. Trino runs as a second query engine with masking applied, accepted by the product owner on 2026-12-03 (`QS-13`) | Yes: Databricks shows 64,000 rows and downloads up to 5 GB | `QS-5` part 2; `QS-10` to `QS-12` |
| Ask in plain language, get SQL | **Partial.** The chat's SQL runs inside the user's permissions with masking and row filters. It learns what a table means from the source's registry and from drafted descriptions a person can correct in Data Explorer's Schema tab. Accepted by the product owner on 2026-12-03 (`GOV-14`) | Yes, inside the user's permissions | `AI-16` |
| Scale out across servers | **Missing.** One server | Yes: elastic | Wanted later (product owner, 2026-11-04; `OPS-3`) |
| Query other systems in place, without loading | **Missing** | Yes | Yes |

#### Governance

| Capability | Ours | Competitors | Gap |
| --- | --- | --- | --- |
| Query tenancy | **Partial.** A query and a saved query are scoped to the caller's tenant — another tenant's uploaded table is refused with the same 404 as a missing table, and the shared catalog belongs to the tenant named in `CATALOG_TENANT_ID` (`SEC-20`). Authored pipelines and the Gold export are scoped too (`SEC-50` slice 1, #281, 2026-10-30): a pipeline reads as its own tenant, and a job with no user acts as the catalog's tenant. Dashboards, embeds, public links and alerts are not yet (slice 2) | Yes | `SEC-50` |
| Roles and permissions | **Have** | Yes | — |
| Classify and mask sensitive columns | **Have.** Proven end to end (gate `ops/g8`). Since `WEB-3` (#376) a column's sensitivity and masks are set on the table's columns, and Access rules lists what is enforced | Yes | — |
| Row-level rules | **Partial.** The policy engine applies row filters and masks on read; masking is proven end to end (gate `ops/g8`), row filters are not gate-tested | Yes | Prove row filters |
| Catalog and search | **Partial.** Search finds a table by its name, columns, tags, description or owner, forgives a typo and ranks (`DATA-11`, accepted 2026-10-23; speed on 10,000 tables not measured, and a typo that matches only a table's name carries no "approximate match" label, `DATA-24`, `DATA-32`). Certified and deprecated marks, governed tags, and the marks in the chart builder and Query Studio are built and accepted (`DATA-12`, 2026-10-23); per-user table visibility is not built | Yes: columns, tags, certification | `DATA-12`, `DATA-20`, `DATA-24` |
| Lineage | **Partial** | Yes, including outside systems | Depth |
| Data quality checks | **Have.** A library of ready checks, freshness and volume anomaly detection, incidents, and alerts on a failed check (`DATA-14`, released 2026-12-13) | Yes: ready check libraries, anomaly detection | — |
| Audit trail | **Partial.** 182 of the 224 routes that change something record an audit row (identity, policies, governance, connectors, pipelines, sharing, the assistant's actions, and now dashboards, saved queries, alerts, report subscriptions and the settings); the other 42 are excluded, each with a listed reason. `GOV-1` closes it. | Yes | Full coverage |
| Single sign-on | **Partial.** The sign-in start, callback and provider-list routes exist in the API; not tested against a real identity provider. | Yes | Test it |

#### Business intelligence

| Capability | Ours | Competitors | Gap |
| --- | --- | --- | --- |
| Dashboards with filters, cross-filter and drill | **Partial.** One year filter; no relative dates, number, text or linked filters; drill-down missing for nine chart types | Yes, every plan | `BI-18`, `BI-9` |
| Calculated fields | **Missing** | Yes: Metabase about 100 functions | `BI-8` |
| Chart types | **Partial.** About two dozen, including maps, sankey, sunburst, box plot, calendar; no pivot table, KPI comparison, raw-row table or Gantt | Yes | `BI-16` |
| Chart formatting | **Partial.** The saved number format is ignored; one palette | Yes | `BI-17` |
| Share by link and embed in other sites | **Partial.** Embed tokens need an expiry, can be withdrawn, and open only on the sites a dashboard lists (`SEC-12`, released 2026-12-13). Expiry and passwords for public links are built and in acceptance (`BI-19`) | Yes; often a paid extra | `BI-19`, `BI-26` |
| Alerts on a threshold | **Partial.** Email and webhook; one aggregate per table, re-fires every check | Yes | `BI-19` |
| Scheduled reports with PDF or spreadsheet attached | **Released** (#204, 2026-10-26; released by the product owner 2026-11-21 on the planner's run, since the owner does not check e-mail in the dev setup). Email on a schedule with the dashboard as PDF and charts as Excel or CSV; needs SMTP and the PDF settings below. The assistant can set one up (`AI-10`) | Yes, all three BI tools | `RPT-1`, `BI-35` |
| Export to PDF or spreadsheet | **Released** (#204, 2026-10-26; accepted by the product owner 2026-11-16). A server-made PDF of every tab (Gotenberg), chart data as Excel or CSV up to 1,000,000 rows, a chart as PNG (`BI-37`); the assistant gives the same links (`AI-10`). Off until `CONSOLE_INTERNAL_URL` is set (`docs/OPERATIONS.md`, `REL-18`); image cards print from the content sites; web cards do not (`BI-42`) | Yes | `BI-1`, `BI-36`, `BI-42`, `REL-18` |
| Shared business definitions (a governed metrics layer) | **Partial.** Built-in dashboard cards are defined once in code; users cannot define and reuse their own metrics | Yes, all three BI tools | User-defined metrics |
| Mobile app | **Missing** | Tableau and Power BI | Decide if wanted |
| Import dashboards from another BI tool | **Missing** | Databricks imports Tableau and Power BI | Helps switching |

#### AI

| Capability | Ours | Competitors | Gap |
| --- | --- | --- | --- |
| Assistant that performs actions, not only answers | **Have** | Yes, recently | — |
| Human approval before a risky AI action | **Have**, built in. Accepted by the product owner on 2026-12-03 (`GOV-13`) | Varies | A strength |
| Assistant builds charts and dashboards | **Partial.** Builds them; cannot rename, arrange or delete them | Yes | `AI-1`, then one assistant item per BI item |
| Assistant aware of the page you are on | **Have**. Accepted by the product owner on 2026-12-03 (`AI-14`) | Yes | — |
| AI functions inside SQL | **Missing** | Yes | Decide if wanted |
| Search over documents | **Missing** | Yes | Yes |
| Build and run your own agents | **Parked** (digital employees) | Yes | Parked on purpose |
| Train and serve models | **Missing** | Databricks, Fabric | Likely out of scope |

#### Running it

| Capability | Ours | Competitors | Gap |
| --- | --- | --- | --- |
| Hosted cloud service | **Missing** | Yes; it is their main form | Possible later |
| Self-hosted | **Have** | Mostly no | A strength |
| High availability | **Missing** | Yes | Yes |
| Backup and restore | **Partial.** Procedures exist; no tested restore time | Yes, managed | Test it |
| Usage and cost view | **Have.** Usage page and API route | Yes | — |
| API for everything | **Have** | Yes | — |
| Several organisations in one install | **Partial.** One organisation's data per install | Yes | Later |

### Where we are ahead

- BI is included in the same product and login.
- Approval of AI actions is built in.
- It can run on the customer's own servers.
- It shows "Not measured" instead of inventing a number, and says
  "unsupported" instead of pretending.

### Where the biggest gaps are

1. Open security findings in the Data module and Query Studio (section 3).
2. Dashboard depth: filters, calculated fields, formatting, scheduled
   reports.
3. Business-app connectors: eight of ten built, none tried on a real
   account (`SRC-3`, `SRC-27`); the second wave is not started.
4. Query Studio basics: autocomplete, results, saved queries.
5. Scale beyond one server.
6. Richer transformations in the console (joins, aggregations).
7. Notebooks and Python, if we decide we want them.

---

## 3. What it does not do

Stated plainly, for anyone describing the product to a customer. More detail
in `docs/KNOWN-LIMITATIONS.md` (moved from the README, 2026-11-05).

**Data**
- Business-app connectors (Salesforce, ServiceNow, Google Analytics 4,
  HubSpot, Zendesk, Confluence, Dynamics 365, SharePoint) have been tried
  only against mock vendors, not a real account. Workday Reports and
  NetSuite are not offered until they are. Google Analytics loads reports
  you define, not raw events; Confluence and SharePoint load pages and list
  items, not files; a Workday report is read in full each run; several
  vendors report no deletes (the connector page says which).
- Curated tables are in open format only when publishing is switched on for
  that table; it is off by default. A published table holds every past
  copy; outside readers must pick the latest. Tables over 5,000,000 rows
  are refused. A background merge in the engine can cause one extra copy.
- Outside tools read published Gold tables only through the API
  (`/api/iceberg`), with a service identity that has `iceberg:read`, and
  each table read is counted per tool (`DATA-5`). An operator must first
  publish storage at `OUTSIDE_S3_ENDPOINT`; until then the console says
  "Not measured". Tenant warehouses and Silver tables are not served yet.
- Raw table history is never trimmed.
- A plain row count on a change-captured table can overcount on some engine
  versions. The product's own queries avoid this; a hand-written one may not.

**Queries and dashboards**
- One engine; no querying other systems in place. Querying a table as it
  was earlier works from a version picker, but no test yet proves masking
  applies to past versions (`DATA-16`).
- File upload takes CSV, TSV, Excel, Parquet, JSON, JSON Lines, Avro, gzip
  and zip (`DATA-17`, `DATA-18`, accepted 2026-11-02): up to
  10 files into one table, up to 2 GB per upload (measured for one load at a
  time; two at once, a Parquet row group larger than memory, and Avro and zip
  at large sizes are not measured, `DATA-33`, `DATA-34`), no row cap, and
  guessed, editable column types.
- Dashboards filter by year only; there are no calculated fields.
- Query Studio shows up to 64,000 rows by default, or 10 MB of row data,
  whichever comes first, and the banner says which limit cut the result. The
  administrator's row limit ranges from 100 to 100,000. A chart built on a
  saved query is limited to 2,000 rows and 30 seconds.
- PDF export and scheduled reports are released; both are off on a
  fresh install until `CONSOLE_INTERNAL_URL` is set (`REL-18`). A PDF has no
  web cards (`BI-42`).

**AI**
- Needs a model endpoint. Works over tables, not documents.
- Digital employees are not available.

**Security**
- Login rate limiting and session cleanup are merged (PR #67), not yet
  accepted. Single sign-on exists in the API but has not been tested
  against a real identity provider.
- Open findings from the 2026-10-07 code audits, fixed before feature work:
  connection tests and alert webhooks can reach internal addresses
  (`SEC-15`, `SEC-10`); raw database errors reach the screen on dashboard
  tiles and embeds (`SEC-11`). The full list is `SEC-10` to `SEC-21` in
  `BACKLOG.md`.
- The audit trail does not cover every console change: 42 of the 224 routes that change something are excluded, each with a listed reason (the audit trail's Decision 1).
- The backend was ported and reviewed by AI agents, with no full human
  security review. A previously internal key is in the public git history
  (`SECURITY.md`).

**Running it**
- One server. No high availability.
- If the application database is unreachable the service still starts, and
  affected pages return errors.
- Workspace settings cannot be changed.

Earlier product documents (the old product spec, feature coverage table,
UX flows and similar) were moved to [`docs/archive/`](../archive/) on
2026-10-15 (`DOC-1`). The sales playbook still describes an older
positioning (decision 6 below). Where any document differs from this file,
trust this file and the code.

---

## 4. What blocks production

"Ready for production" means: it can be installed for a second customer and
run without the product owner fixing things by hand.

| # | Blocker | What clears it |
| --- | --- | --- |
| 1 | Most features are not accepted yet. "Built" means merged, not checked by a person | Run the acceptance checklist for each feature, starting with what a demo shows |
| 2 | A leaked key is in the public git history | Confirm it was rotated; decide whether to rewrite history |
| 3 | ~~No human security review~~ | Not a blocker: the product owner dropped it on 2026-10-30 (`SEC-4`) |
| 4 | ~~The main branch can be changed without review~~ | Cleared 2026-10-30: `main` requires five checks and blocks force-pushes (`REL-1`, `docs/CI.md`) |
| 5 | No support commitment to put in a contract | Decide one (`reference/support-model.md`) |
| 6 | ~~Open high-severity security findings~~: connector password theft (`SEC-14`, accepted 2026-11-02) and connection tests reaching internal addresses (`SEC-15`, accepted 2026-10-23) are closed; the rest are under Now in `BACKLOG.md` | Fix the security items under Now in `BACKLOG.md`; their specs are in `specs/` |
| 7 | ~~A fresh install refuses its scheduled work and the shared catalog until `CATALOG_TENANT_ID` is set by hand~~ | Fixed in 0.2.1 (`REL-10`, #371): install and update set it to the group tenant when it is empty. 0.2.1 is tagged (2026-11-04) and waits for the owner to publish it |
| 8 | ~~Previewing a Parquet file in an S3 files connector could end the API for every tenant~~ | Fixed in 0.2.1 (`SEC-55`, #370): the preview reads the file's tail in the separate reader process. Waits for the owner to publish 0.2.1 |
| 9 | A truly offline install fails on first start: five init containers install packages from the internet while the stack starts, and the release's air-gap proof does not block that | Proposed fix `REL-16` (an init image shipped in the bundle; the proof blocks all outbound traffic); the owner has not decided |

Not blockers, but will be found in a customer's evaluation: full audit
coverage, single sign-on, tested backup restore, cleanup of old table
versions.

### Risks worth knowing

The base's Risk fields: Owner (the module's owner, held in the base),
Likelihood and Impact (High / Medium / Low), and the Mitigation. The
Likelihood and Impact ratings are the planner's estimate, not yet confirmed
by the product owner.

| Risk | Why it matters | Likelihood | Impact | Mitigation |
| --- | --- | --- | --- | --- |
| We claim something that fails in a customer's test | Costs more than the claim was worth | Medium | High | Section 3 lists every limit plainly; a status is Have only when it matches or beats the best competitor |
| A wrong number is shown without an error | The most damaging kind of failure for a data product | Low | High | Principle 2: show "Not measured" or "unsupported", never an invented value; gate `ops/g8` proves masking end to end |
| Everything depends on one person and AI agents | Decisions must be written down; that is what this folder is for | High | High | Every decision is written down in `docs/core/`; the base holds who owns and who accepts each item |
| Chasing every competitor feature | We cannot match three large platforms | Medium | Medium | Section 5 picks the gaps a switching customer hits first; the `DEC-*` list says no to the rest |

---

## 5. What is next

Proposed order. The product owner decides. No dates: nothing is estimated.

The direction: **be a credible replacement for a data platform plus a BI
tool, for a mid-sized company.** That means closing the gaps a switching
customer would hit first, not matching every feature.

### Now

| Item | Why |
| --- | --- |
| Accept the merged features: session cleanup (`SEC-5`), file upload (`DATA-9`). Gold publishing (`DATA-1`), result caching (`BI-4`), upload formats (`DATA-17`) and upload folders (`DATA-35`) were accepted on 2026-11-20; login lockout (`SEC-2`) and connector credential protection (`SEC-14`) released on 2026-12-07; the dashboard reader (`BI-61`), data quality (`DATA-14`), Kafka and REST sources (`DATA-60`) and embed tokens (`SEC-12`) on 2026-12-13; Silver publishing (`DATA-4`), latest-copy tables (`DATA-6`), outside readers (`DATA-59`), and per-table Iceberg sync (`DATA-66`) on 2026-12-20 | Blocker 1; merged is not accepted |
| Fix the security findings under Now: `SEC-10`, `SEC-11`, `SEC-13`, `SEC-14`, `SEC-15` | Blocker 6; they come before feature work |
| Clear blockers 2 and 4 | Small, and they are embarrassing if found |

### Next

One task list per module, each task with a spec in [`specs/`](specs/) and
an order in its roadmap phase.

| Module | Item | Why |
| --- | --- | --- |
| Dashboards | Filters, time grain, calculated fields, tables and KPIs first (`BI-18`, `BI-9`, `BI-8`, `BI-16`); then the builder, joins, metrics, formatting, layout, reports and sharing | The gaps a Metabase user hits on day one |
| Assistant for dashboards | `AI-1`, `AI-12`, `AI-15` now; each other `AI-` item ships with its BI item | Agentic-first: what a user can click, they can ask for (`AGENTS.md`) |
| Data | Fix and test every connector (`SRC-6`, `SRC-9`), failure alerts and schema changes (`SRC-7`, `SRC-8`), then the catalog (`DATA-11` to `DATA-16`) and upload depth (`DATA-17` to `DATA-19`) | Make what we advertise work before adding more |
| Query Studio | Its security fixes (`SEC-19` to `SEC-21`); ~~editor, results, saved queries and history (`QS-1` to `QS-4`)~~ accepted 2026-11-14 | Every SQL user expects these |
| Security and platform | `SEC-16` to `SEC-18`, single sign-on (`SEC-3`), audit coverage (`GOV-1`), row filters (`VER-1`), table cleanup (`OPS-1`), usage view (`OPS-8`) | Found in every evaluation |
| Pipelines | Pipelines built from steps: SQL steps first, then joins and aggregations as forms (`BLD-1`) | Today a pipeline reads one table and has five operations; anything else needs SQL written outside the builder |

### Later

| Item | Why later |
| --- | --- |
| Run on several servers | A stated goal; larger work |
| Business-app connectors, the rest (`SRC-3` follow-ups `SRC-26` to `SRC-31`): the second wave by customer demand, real-account tests | The first ten are built in #216 (eight supported); the second wave of about 45 waits for demand |
| Snippets, charts from SQL results, and dashboard filters and dropdowns from parameters (`QS-5` part 2 and later) | The bridge from Query Studio to dashboards, after the basics. Part 1 (parameters in SQL) accepted 2026-11-14 |
| Instant copies of a table; self-refreshing tables | Expected by Snowflake users |
| Import dashboards from other BI tools | Eases switching |
| Search over documents | Needs a vector store |
| Hosted cloud version; enterprise edition | Business decisions |

### Decide whether we want these at all

Notebooks and Python, dbt support, AI functions in SQL, model training, a
mobile app, data sharing between organisations. Competitors have them. Each
is large. Saying no to some is how the product stays simple.

---

## 6. Decisions waiting on the product owner

These are the product-level decisions. Each is tracked as a Decision record
in `BACKLOG.md` (Decide section: Options, Recommendation, Decider), which is
the single list the base mirrors. The table here is the summary.

| # | Decision | Recommendation |
| --- | --- | --- |
| 1 | Which role may publish a table in open format | Platform admins only for now. Today the Data Engineer role cannot |
| 2 | What switching publishing off does | Stop updating; keep the table |
| 3 | The "decide whether we want these" list in section 5 | Say no to model training and mobile app; defer the rest |
| 4 | Which competitor is the one to beat | Per module, as the specs already use: Metabase for dashboards (Tableau as the ceiling), Databricks for Data and Query Studio, Airbyte for connectors |
| 5 | What happens to the old documents | Decided 2026-10-15 (`DOC-1`, product owner's instruction): all archived in `docs/archive/`; section 2 of this file is the coverage table, so `FEATURE_COVERAGE.md` was archived rather than rewritten |
| 6 | Rewrite the sales playbook around the new positioning | Yes; it leads with on-premises, which is no longer the main message |
| 7 | Which assistant actions need human approval (`DEC-8`) | Also making a dashboard public or embeddable, changing who can see it, and email outside the company |
| 8 | How to get business-app connectors (`DEC-9`) | Decided 2026-10-19: dlt verified sources where one exists (four of the ten), dlt's `rest_api` source for the rest; all on our dlt loader |
| 9 | Data and Query Studio edge cases (`DEC-10`) | Drop or defer all six |
| 10 | The four login defaults (5 failures in 15 minutes, 5-minute lock, 30-day retention, no off switch) | Keep them |
| 11 | Every target marked *(proposed)* in `specs/` | Confirm or change on each feature page before its plan is written |

Decided on 2026-10-06 and 2026-10-07: the BI scope (write-back, curated
datasets, data preparation, sets, PowerPoint export and automatic dashboards
rejected; see `reference/competitive-comparison.md`), Query Studio as its
own module, and the strict Have rule above.

---

## Sources for the competitor columns

- [Snowflake Complete Guide 2026](https://sqlyard.com/2026/04/24/snowflake-complete-guide-2026-architecture-pipelines-cortex-ai-and-genai-in-production/)
- [Snowflake Data Engineering in 2026](https://sparkeighteen.com/blog/snowflake-data-engineering-in-2026-the-platform-the-pipeline-and-the-governance-layer/)
- [Everything Databricks announced at Data + AI Summit 2026](https://qubika.com/blog/everything-databricks-announced-dais-data-ai-summit-2026/)
- [Lakeflow Connect](https://www.databricks.com/blog/unify-your-marketing-data-lakeflow-connect)
- [What is Microsoft Fabric](https://learn.microsoft.com/en-us/fabric/fundamentals/microsoft-fabric-overview)
- [Microsoft Fabric enterprise guide 2026](https://www.epcgroup.net/microsoft-fabric-enterprise-guide-2026)
- [Power BI vs Tableau vs Metabase (2026)](https://valiotti.com/powerbi-vs-tableau-vs-metabase/)
- [Power BI vs Metabase (2026)](https://ecosire.com/blog/power-bi-vs-metabase-comparison)
