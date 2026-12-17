# SRC-51..57 — change-capture fixes from the QA rounds of 2026-11-27 and 2026-12-14

Planner/reviewer: Claude Opus. Developer: a non-Opus agent. Base: `origin/main`
at `6ea222fb6`, branch `fix/src-51-cdc-qa-findings`. The plan was first written
at `b6617a3e7` with the IDs `SRC-50..54`; `SRC-50` was taken on `main` meanwhile
(#807), so every ID moved up by one. One pull request, opened as a draft so the
full Rust build and the `g4-*` gates run in CI, not on the development machine.

## Why

Change capture (`SRC-4`) was tested on staging against real sources. Each row
was reproduced there.

| ID | QA case | What happened |
|---|---|---|
| `SRC-51` | (new, Major) | Deleting a PostgreSQL CDC connector tried to drop a publication another live connector captures through. |
| `SRC-52` | `LH-SRC-4-06`, `-19` (Fail) | A MySQL login without `LOCK TABLES`/`RELOAD` passed every setup check, then Debezium failed. A failed capture says why only for Oracle. |
| `SRC-53` | `LH-SRC-4-16`, `-17`, `-19` (Fail) | With the PostgreSQL source stopped for 11 hours the console showed `running` and `up_to_date`, gave no reason, and the lag alert never opened. |
| `SRC-54` | `LH-SRC-4-03`, `-12` | A connector whose capture is `failed` keeps the badge `healthy`. |
| `SRC-55` | `LH-SRC-4-03`, `-12` | A capture that failed because the source was not set up stays `failed` after every check is `ok`. On 2026-12-14 an Oracle capture did not recover after saving the same settings again, nor after Pause and Resume; only changing the table list and changing it back restarted it. |
| `SRC-56` | `LH-SRC-4-09`, `-15` | (a) SQL Server: without `SELECT` on the `cdc` schema all three checks were `ok`, the capture `running` and the connector `healthy`, and for 12 minutes no row arrived; the snapshot started 9 seconds after the grant. (b) Saving against a source that is not ready answered 503 "Kafka Connect is not reachable right now" after 10 seconds: the worker was up and still checking the source; the request timed out. |
| `SRC-57` | `LH-SRC-4-13` | The console's MongoDB CDC form has no TLS choice and leaves `sslMode` out, so the server reads `require`; a source without TLS can only be set up through the API. |

## Decisions

1. **SRC-51.** Deleting a connector never drops a slot or a publication that
   another registered connector still names on the same source (same host,
   port and database). The delete goes on (204) and the log names the object
   kept and the connector that still uses it. Nothing else about deprovisioning
   changes (R5 stays covered: a slot nobody else names is still dropped).
2. **SRC-52 (checks).** MySQL setup checks gain one check, `snapshot
   privileges`: `ok` when the login holds `ALL PRIVILEGES`, or `RELOAD`, or
   `LOCK TABLES` on `*.*`; `missing` otherwise, with the command
   `GRANT RELOAD, LOCK TABLES ON *.* TO <account>;`; `unchecked` when the
   grants could not be read (same rule as `mysql_grants`). Debezium's default
   snapshot takes a global read lock (needs `RELOAD`) and falls back to table
   locks (needs `LOCK TABLES`); having neither is what failed on staging.
3. **SRC-52 (traces).** The change-capture answer explains a **failed**
   capture for every driver, not only Oracle: the trace is matched against
   fixed fragments and turned into fixed setup checks. The trace itself is
   never shown (principle 4). Fragments, at least:
   - MySQL `"'LOCK TABLES' privilege"` or `"RELOAD privilege"` → `snapshot privileges` missing (decision 2's check and command);
   - MySQL `"REPLICATION SLAVE"` / `"REPLICATION CLIENT"` with "Access denied" → `replication privileges` missing;
   - PostgreSQL `"Creation of replication slot failed"` or `"must be superuser or replication role"` → the existing PG replication-attribute check, missing;
   - any driver `"Communications link failure"`, `"Connect timed out"`, `"Connection refused"`, `"UnknownHostException"` → a new check `source reachable`, missing, message "Kafka Connect could not reach the source database.", no command.
   An unknown trace gives no checks (as today).
4. **SRC-53.** Two changes, both needed:
   a. **Heartbeats.** Every Debezium config the store renders sets
      `heartbeat.interval.ms=30000`. The applier sensor reads the newest
      record timestamp of each connector's heartbeat topic
      (`__debezium-heartbeat.cdc.<connector id>`, Debezium's default prefix
      plus our `topic.prefix`) and posts it with the lag report as
      `heartbeatAtMs` (per connector; absent when the topic is absent or
      unreadable, never invented). The API stores it (new column on the
      connector's capture state, new migration). In `table_lag`, when a
      heartbeat time is known and older than `HEARTBEAT_STALE` (3 minutes),
      the table is **not** up to date: it is `Behind` with
      `now - max(last_source_ts, heartbeat_at)`. When no heartbeat was ever
      stored, today's behaviour holds (connectors provisioned before this
      change).
   b. **Not knowing is alertable.** `alert_step` treats a table that is
      `NotKnownSince { since }` for longer than the limit as a crossing
      (seconds = `now - since`), with the alert text saying the lag is not
      known since that time (fixed words). It must therefore take `now`.
      "Back under" keeps its rule (every table known and under the limit).
   Also find out why `observed_at` alternated during the outage (sensor
   reports skipped for some ticks): report the cause in the handoff; fix it
   only if it is inside `cdc_apply.py` and small.
5. **SRC-54.** When the change-capture answer finds the capture `failed`, the
   connector's health becomes `unhealthy` (one store call, idempotent); when it
   is `running` again, health goes back to `healthy`.
   Amendment (2026-12-14): do it where the applier's lag report is evaluated
   (`routes/capture_lag.rs`, every 30 s), not in the `GET`: a badge must not
   depend on someone opening the tab, and a read must not write. Going back to
   `healthy` happens only if the capture set the connector `unhealthy`; record
   that fact in the migration of decision 4a.
6. **SRC-55.** New route `POST /api/connectors/{id}/change-capture/restart`
   (permission `connector:manage`, audit action `connector.capture_restart`):
   404 unknown connector, 409 "this connector does not capture changes" for a
   non-CDC connector, 503 when Kafka Connect is not configured or unreachable
   (fixed text), else Kafka Connect `restart?includeTasks=true&onlyFailed=true`
   and `{"restarted": true}`. The console's change-capture panel shows a
   **Restart** button only when the state is `failed`, for users who can
   manage the connector.
   Amendment (2026-12-14): the button alone is not enough. `cdc_lifecycle::provision`
   (a save) also restarts the connector when Kafka Connect reports it `FAILED`
   after the config was put: Kafka Connect ignores an unchanged config. A
   restart refused or timed out after a good save is a warning in the log, not
   an error of the save. The 503 text for the route separates "not configured",
   "not reachable" and "did not answer in time" (decision 7b).
7. **SRC-56.** a. `mssql_checks` gains one check, `Read access to the cdc
   schema`, from `SELECT HAS_PERMS_BY_NAME(N'cdc', N'SCHEMA', N'SELECT')`:
   1 → `ok`; 0 → `missing` with `GRANT SELECT ON SCHEMA::cdc TO [<user>];`
   (the user bracketed, `]` doubled); NULL or unreadable → `unchecked`, with
   the message saying the schema exists only once CDC is enabled on the
   database. Only this permission: it is the one staging proved blocks data.
   b. A request to Kafka Connect that timed out is `ConnectError::TimedOut`,
   a class of its own, still 503, with the fixed sentence "Kafka Connect did
   not answer in time; it may still be checking the source". `Unavailable`
   keeps its sentence for a worker that could not be reached. `put_config`
   and `validate_config` get a longer per-request timeout of 30 s (the worker
   dials the source inside them); every other call keeps 10 s. Check that no
   proxy or client timeout on the path is shorter, and say what was found.
8. **SRC-53, a silent source.** Heartbeats (decision 4a) also explain: when
   the connector is `running`, not paused, and its heartbeat is older than
   `HEARTBEAT_STALE`, the change-capture answer carries `silentSince` (RFC
   3339), and the panel says "No sign of life from the source since <time>.
   Kafka Connect keeps trying." It does not claim the source is down: that is
   not known. A paused connector sends no heartbeat, so staleness is measured
   from the later of the last heartbeat and the last resume, never across a
   pause. A source with no heartbeat ever stored shows nothing.
9. **SRC-57.** The MongoDB CDC form offers the same TLS choices as the other
   CDC form (`CDC_SSL_MODES`, default `DEFAULT_CDC_SSL_MODE`), always sends
   `sslMode`, and keeps an unknown stored value selectable, as `cdc-dial-form.tsx`
   does. One help line: every TLS mode checks the certificate against the
   capture worker's trust store.

## Anchors (first read at `b6617a3e7`; the files that changed since were read again at `6ea222fb6`)

- Deprovision call sites: `rust/crates/lakehouse-api/src/routes/connectors.rs:2690-2760` (names from the dial, legacy slug names), `:2770-2845` (`deprovision_with_names`, dial + `drop_slot_and_publication`); the work: `rust/crates/lakehouse-api/src/connector_deprovision.rs:270-330`.
- MySQL checks: `rust/crates/lakehouse-api/src/cdc_setup_check.rs:263` (`mysql_checks`), `:330-364` (`has_replication_grants`, `mysql_grants`); helpers `ok`/`missing`/`unchecked` at `:45-70`; Oracle trace checks `:764`.
- Where the trace is read: `rust/crates/lakehouse-api/src/routes/connector_runs.rs:479-505` (Oracle only today); `crate::cdc_lifecycle::failure_trace` `cdc_lifecycle.rs:326`; `KafkaConnectClient::restart` used at `cdc_lifecycle.rs:153`; status words `kafka_connect.rs:133-160`.
- Debezium configs: `rust/crates/lakehouse-store/src/cdc.rs:535-575` (common keys), PG `:609-616`, MySQL `:630-640`, SQL Server `:654`, Oracle `:707`, Mongo `:847`.
- Lag: `rust/crates/lakehouse-api/src/capture_lag.rs:59-90` (`table_lag`), `:145` (`alert_step`); evaluation on each report `routes/capture_lag.rs:215-250`; read for the console `routes/capture_lag.rs:396-420`; store `rust/crates/lakehouse-store/src/capture_lag.rs:29-130`. Migrations in `rust/migrations/` (last `0170` at the base; take the next free number).
- Applier sensor: `dagster/dispar_orchestrate/cdc_apply.py:962` (`_topic_backlog`), `:988` (`backlog_by_table`), `:1028` (the lag post), `:1060-1100`.
- Policy: `rust/crates/lakehouse-api/src/policy/connectors_uploads.rs:105-108`; route auth test `tests/route_auth.rs`; audit coverage `src/audit_coverage.rs:~400`.
- Console: `src/features/connectors/connector-change-capture-panel.tsx` (+ `.test.tsx`), `src/services/contracts/connectors.ts`, `src/services/clients/connectors.ts`.
- Save and restart: `cdc_lifecycle.rs:92-162` (`provision`), `after_save` `:167`; Kafka Connect client `kafka_connect.rs:65` (`REQUEST_TIMEOUT`), `:73-105` (`ConnectError`), `:267` (`put_config`), `:301` (`validate_config`), `:374` (`restart`), `send` `:412`.
- SQL Server checks: `cdc_setup_check.rs:419` (`MssqlFacts`), `:436` (`mssql_checks`); its statements are in the probe (`connector_probe.rs`).
- MongoDB form: `src/features/connectors/dial-forms/cdc-mongo-dial-form.tsx`; the TLS choices `cdc-dial-form.tsx:29-149`.

Line numbers are a guide: if one moved, find the symbol. If a decision does not
fit the code, stop and report it.

## Tasks (one commit each, in this order)

0. **Done already, rebased on the base:** `SRC-51` (`20ee0807d`), `SRC-52`
   checks (`60d173bff`), `SRC-52` traces (`e0e8989e0`). Their code comments
   still carry the old IDs: `SRC-50` → `SRC-51` and `SRC-51` → `SRC-52` in the
   lines those commits added (not in lines that were on `main`, where `SRC-50`
   is the OAuth item). One commit.
1. **SRC-56** (decision 7). *Check:* unit tests for the new check (1, 0, NULL,
   a user with `]`); mocked Kafka Connect: a slow answer → `TimedOut` and its
   sentence, a refused connection → `Unavailable`; update the `g4-mssql` gate's
   expected settings.
2. **SRC-55** (decision 6 and its amendment). *Check:* route tests
   404/409/503/200, `route_auth` both ways, audit coverage; a save with Kafka
   Connect reporting `FAILED` sends one restart, with `RUNNING` none; panel test
   (button only when failed and allowed).
3. **SRC-54** (decision 5). *Check:* mocked `FAILED` → `unhealthy`; `RUNNING`
   → `healthy` only when the capture set it unhealthy (a failed connection test
   must not be overwritten by a running capture).
4. **SRC-53 heartbeats** (decision 4a) and **silent source** (decision 8).
   *Check:* `table_lag` (stale → Behind, fresh → UpToDate, none → as before,
   just resumed → not stale); the store column; every driver's config carries
   `heartbeat.interval.ms`; Python tests without network; panel test. Confirm
   from the compose file or Kafka Connect's settings that the heartbeat topic
   can be created, and that the applier does not treat it as a table topic.
5. **SRC-53 alert** (decision 4b). *Check:* not known 10 min, limit 15 →
   nothing; 20 min → crossed; open + not known → nothing; all known and under →
   back under.
6. **SRC-57** (decision 9). *Check:* form test: the choice is shown, the
   default is sent, a stored `disable` is kept.
7. **Docs.** `docs/core/BACKLOG.md` rows `SRC-51..57` (Task, Data, P1 for
   51–53 and 55–56, P2 for 54 and 57, In Progress, the QA cases as the source)
   in the style of `SRC-50`, and their Dates rows if `SRC-50` has one;
   `docs/core/features/databases-and-change-capture.md` where behaviour
   changed. No names of people, hosts or addresses.

Assistant parity: not a BI feature, no assistant change.

## Verification

Development machine: 11 GB RAM, so one cargo job at a time with
`CARGO_BUILD_JOBS=2` and `CARGO_TARGET_DIR=$HOME/.cache/lakehouse-cdcfix-target`.
Per Rust commit, locally: `cargo fmt --check`, `cargo clippy -p <crate>
--all-targets -- -D warnings`, and `cargo test -p <crate> --lib <filter>` for
the new unit tests. Not locally: the workspace build, integration tests that
need a database, the `g4-*` gates; they run in CI on the draft pull request and
are *not verified* in the handoff until the run is quoted. TypeScript and
Python checks run in full locally.

## Out of scope

The load findings of the business-app connectors; `LH-SRC-4-18` (Oracle batch
over TLS); the `sslMode` names; merging.

## Handoff

Tasks 0 to 7 are done, on base `6ea222fb6`. Nothing is pushed.

**Read first:** `lakehouse-api` was **not** linted or tested locally at the
head, and no Rust unit test was run at all. CI on the draft pull request is
the first compile of its test code since `SRC-56`.

### Commits

| Commit | What |
|---|---|
| `dda5582b8` | Task 0, the renumbering (also the `rustfmt` fixes the three earlier commits lacked) |
| `4c1cc2e58` | `SRC-52` test fix for `clippy::assert_is_empty` |
| `3b581e545` | `SRC-56` |
| `0c6ac63b6` | `SRC-55` |
| `8afe321e7` | `SRC-54` (migration `0171`) |
| `d84574b1f` | `SRC-53` heartbeats and silent source (migration `0172`; review item 1, the QA IDs in its header, is in this commit) |
| `ca1cb98c7` | `SRC-53` one heartbeat read for all connectors (review item 3b) |
| `3f83df10f` | `SRC-57` |
| `e110e6acd` | `SRC-55` fix: the restart route was missing from the policy table's two counts |
| `9f501343d` | `SRC-53` alert |
| `52c88f133` | Review item 2 |
| `2c719aa15` | Task 7 |

`0c6ac63b6` to `3f83df10f` do not compile `lakehouse-api` on their own (the
missing counts, fixed by `e110e6acd`). Squash or merge the branch whole.

### Checks

Ran, on the head's content unless a commit is named:

- `cargo fmt --check`: exit 0.
- `cargo clippy -p lakehouse-api --all-targets -- -D warnings`: passed on the
  `3b581e545` tree only.
- `cargo clippy -p lakehouse-store -p lakehouse-api --all-targets`: never
  exited 0 after `3b581e545`. `lakehouse-store` is inferred clean for its
  current sources (later runs did not check it again, and neither it nor the
  migrations changed since `d84574b1f`).
- `bun run typecheck`: exit 0. `bun run lint`: 0 errors, 14 warnings, none in
  a file this branch changes.
- `bun run test`: 5779 pass, 1 skip, **1 fail** (510 files):
  `src/components/sql-editor-fold.test.tsx`, "SqlEditor fold keys". The file
  passes alone (8 pass, 0 fail); this branch touches neither it nor its
  component.
- `python -m pytest dispar_orchestrate -q`: 2953 passed, 1 skipped.
- `ops/lint/check_intra_package_imports.py` and
  `check_bare_iceberg_count.py`: exit 0.

**Not verified:**

- Clippy for `lakehouse-api`, lib and tests, from `0c6ac63b6` to the head. The
  last local run stopped at the two-hour limit while the machine was swapping
  against another build; the planner then stopped local compiles.
- Every Rust unit test, both crates, including the new ones.
- Database tests (`sqlx::test`), `route_auth`, the workspace build and test,
  the `g4-*` gates. `docker compose` was not edited and not run.
- Anything against a running source, broker or Kafka Connect.

### Answers to the review

**(a) Why `observed_at` alternated: not determined.** It moves only when a
sensor post with that table's backlog is accepted. A tick misses it when the
connector list cannot be fetched, the tick fails or passes Dagster's timeout,
the table's backlog cannot be measured (the table is left out), or the post
fails. One coupling could fit the outage: the sensor gives up on a post after
10 s (`schema_observer._TIMEOUT`), the API's handler asks Kafka Connect for
the state (10 s limit) **before** it stores anything, and a handler whose
caller has gone is dropped. A slow state answer would then store nothing. Not
reproduced and not fixed; on the deployment, look for "the capture
observation of ... was not sent" and failed `cdc_apply_sensor` ticks.

**(b) Worst case of one sensor tick.** Dagster 1.13.20 gives a sensor 60 s
(neither `docker-compose.yml` nor `.env.example` sets a longer one). The
heartbeat read, after `ca1cb98c7`: one consumer, one poll when healthy, at
most about 3 s of empty polls, whatever the number of connectors (before:
up to 3 s each). The rest of the tick can still pass 60 s: one post per
connector with a 10 s timeout, so ten connectors against an API that waits on
a hung Kafka Connect take up to 100 s. That existed before for connectors with
a measured table; `SRC-54` adds a post for connectors with none. Not bounded
here. Posts accepted before the deadline are stored. With the broker down,
each new consumer also waits on it; that time was not measured.

**(c) The heartbeat topic can be created** (read from files, not seen on a
running stack): the `kafka` service in `docker-compose.yml`
(`apache/kafka:3.8.0`) does not set `auto.create.topics.enable`, so the
broker's default (on) applies, and no connector sets `topic.creation.*`; the
table topics are created the same way. No `g4` gate asserts the topic. The
applier reads only the topics of the source objects
(`test_the_heartbeat_topic_is_not_one_of_the_table_topics`).

**(d) No timeout on the path is shorter than 30 s.** The console's
`apiFetch` sets none; the Next proxy 310 s (`next.config.ts`); the API
request 60 s (`DEFAULT_REQUEST_TIMEOUT`, `routes/mod.rs`); the Kafka Connect
client 30 s for put and validate, 10 s otherwise, 5 s to connect. But a save
in the worst case (put 30 s, then state, restart and pause sync at up to 10 s
each) can reach the API's 60 s.

**(e) No heartbeat during a snapshot.** In
`debezium-connector-common-3.6.2` (from a local image)
`RelationalSnapshotChangeEventSource` sends one heartbeat when the copy ends
and none while it copies. The worker runs 3.7.0 and the MongoDB connector's
snapshot was not read. The limit is on the feature page.

### Where the code differs from the plan, and open points

- `SRC-53` adds `capture_heartbeat_read_at`: "no sign of life" is claimed only
  while heartbeats are being read. The table lag follows the plan (stored
  heartbeat only), so a heartbeat topic that alone cannot be read for three
  minutes reads behind.
- `SRC-53`: `caught_up_at` does not advance while silent, or an outage would
  move it.
- `SRC-53`: an existing capture sends heartbeats only after it is saved again;
  nothing renders the configs again at start-up. Behaviour until then is as
  before, so **the staging connectors of the QA cases need a save before the
  retest**.
- `SRC-53`: two migrations (`0171` for `SRC-54`, `0172`), one per task.
- That MySQL, SQL Server, Oracle and MongoDB keep sending heartbeats while an
  idle source answers, and that the unwrap transform passes heartbeat records
  through, is from knowledge of Debezium, not verified.
- `SRC-54`: the observations route now accepts an empty `tables`; one existing
  refusal case changed to a body without `tables`. A successful run report can
  turn the badge `healthy` while the capture is failed, until the next report
  (about 30 s).
- `SRC-55`: the existing restart after a changed password still fails the save
  when it is refused; only the new restart of a failed capture is a warning.
- `SRC-56`: a 5 s connect timeout was added, so an address that never answers
  reads "not reachable", not "did not answer in time". The `GRANT` command
  names the dial's login; the database user mapped to it can have another
  name.
- `SRC-57`: on the MongoDB form `require` is labelled "host name not checked",
  not the shared "certificate not checked", which is false for MongoDB.
- `SRC-50` has no Dates row in the backlog, so none was added.

## Review

Round 1 (planner, 2026-12-14), on the whole diff, the earlier `SRC-51` and
`SRC-52` commits included. By reading only: nothing was compiled on the
development machine, on the product owner's rule that Rust builds run in CI.
The verdict on the Rust code is the CI run of the pull request.

**No open BLOCKER.** Two SHOULD-FIX, both closed before the handoff: the QA IDs
in the header of migration `0172`, and the doc comment of `other_capture_names`.

Accepted as they are:

- A heartbeat topic that alone cannot be read reads "behind" after three
  minutes. Fail closed: the other choice would turn a long outage back into
  "up to date" once the broker drops the last heartbeat.
- A connector that copies its tables again reads silent until the copy ends
  (on the feature page).
- A successful load can show a failed capture as healthy for up to one report.

Open, not caused by this branch and not fixed here: one sensor tick posts for
each connector in turn with a 10 s limit, so a hung Kafka Connect and about six
connectors can pass Dagster's 60 s for a sensor (answer b); and the API asks
Kafka Connect for the state before it stores a report, which may be why
`observed_at` alternated (answer a). Needs its own backlog item.

To check on staging before the QA retest, because no gate covers it: the
heartbeat topic exists and moves for each of the five drivers while the source
is idle, and stops when the source stops.

Round 2 (planner, 2026-12-14), on the first full CI run (49310854795, head
`9ab447169`): 45 checks passed and 5 failed. Two failures were in this branch's
tests, not in the product code, and both fixes are accepted:

- `Rust · test 2/6`: 1562 passed, 1 failed. `the_connectors_health_follows_its_capture`
  swapped scoped mocks, which the mock server can answer in the wrong order;
  the test now resets the server for each state (`2200ad64b`).
- `G4 MySQL`: the gate's "missing privilege" login lacked two privileges the
  new `SRC-52` check also asks for, so it now lacks only `REPLICATION CLIENT`
  (`845c797d5`). The gate's later steps had not run yet; the next run is their
  first verdict.

`ci-required` failed because of those two. `cargo audit` and `cargo deny` are
red on `main` too, for the mail library (`SEC-105`). This branch does not touch
dependencies, but both checks are required, so `SEC-105` has to merge first or
someone with the right has to bypass them.

**No open BLOCKER in the diff.** The next CI run decides.
