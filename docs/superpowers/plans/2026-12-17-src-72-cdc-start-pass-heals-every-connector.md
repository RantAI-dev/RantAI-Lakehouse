# SRC-72: after a restart, every change-capture connector gets its password file back

Backlog: `SRC-72` (Task, Data, P1). QA: `LH-SRC-4-03` retest 2026-12-17.
Base: `origin/main` at `9995e3087`. Branch `fix/src-72-cdc-start-pass`.
Planner and reviewer: Claude Opus. Developer: a non-Opus agent.

## Why

The password a change-capture connector dials its source with reaches `Kafka
Connect` as a file on the `lakehouse_cdc_secrets` volume (`tmpfs`,
`cdc_secrets.rs` module doc). A restart of the host empties it, and the API
writes every file again at start (`cdc_lifecycle::reconcile_at_start`).

What staging showed on 2026-12-17 after the VM rebooted at 00:38 UTC (and again
after the API restarted at 03:20 UTC):

- `/run/cdc-secrets/` held three files out of ten change-capture connectors.
- The API log: `change-capture start-up pass will retry` five times with
  "Kafka Connect did not answer in time; it may still be checking the source",
  then `change-capture start-up pass gave up` (03:24:36).
- The PostgreSQL capture's task failed at task start with
  `password authentication failed for user "qa_norepl"`. Without its file the
  worker dials with the literal `${dir:...}` reference.
- "Restart capture" (console) answered 200 and the task failed again the same
  way, because it does not write the file.
- Saving the connector again wrote the file, and the capture ran 16 s later.
  The same Test that minute connected fine, because the probe resolves the
  password itself.

The cause, read at `9995e3087`:

1. `reconcile_once` (`cdc_lifecycle.rs:394`) handles the connectors one after
   another, and any `ApiError::Unavailable` from one ends the whole pass.
   `ConnectError::TimedOut` maps to `Unavailable` (`kafka_connect.rs:110`). A
   `PUT` of a connector whose source the worker cannot reach quickly times out
   after 30 s (`SOURCE_DIAL_TIMEOUT`, `kafka_connect.rs:71`): the worker
   validates the configuration by dialing the source. So one slow or
   switched-off source stops the pass, every attempt starts again from the
   first connector, and the connectors after the slow one never get their file.
2. Six attempts, 10 s apart (`cdc_lifecycle.rs:375`), is about a minute plus
   the timeouts. A cold host boot takes longer than that before the worker
   answers.
3. `provision` restarts a connector only when its file was `Changed`
   (`cdc_lifecycle.rs:150`). After a reboot the file is `Created`, while the
   worker has already started (and failed) the task with no file.
   `restart_if_failed` catches that only if the task has already failed when
   the pass reaches it.
4. `restart_capture` (`cdc_lifecycle.rs:186`) only asks the worker to restart
   failed parts. It never writes the file, so the console's Restart cannot heal
   this. The failed capture's own hint ("Run Test ..., then Restart capture",
   `SRC-68`) therefore leads nowhere in this case.

## Decisions

1. **Files first, worker second.** The start-up pass first writes the password
   file of every change-capture connector. Writing needs only the store and the
   resolver, not `Kafka Connect`. Only then does it talk to the worker. A
   connector whose credential does not resolve is logged and skipped, as today.
2. **One connector's timeout is that connector's problem.** In the worker
   phase, a `TimedOut` or `Rejected` answer for one connector is logged with
   the connector id and the pass goes on to the next one. Only `Unavailable`
   (worker not reachable, refused connection, rebalancing) means the worker is
   not up yet and retries the pass.
3. **Wait for a slow boot.** The pass retries `Unavailable` with a growing wait
   (10 s, 20 s, 40 s, then 60 s) for up to 10 minutes in total, then logs that
   it gave up, as today. The retry only does the worker phase again, because
   the files are already written.
4. **A file that was missing restarts its connector.** At start, a file that
   was `Created` for a connector the worker already has (the `PUT` answered,
   not `NotFound` on restart) is restarted like a `Changed` one. The worker may
   have started the task before the file existed. Saves keep today's rule: a
   connector just created has nothing to restart.
5. **Restart capture writes the file first.** `restart_capture` writes the
   connector's password file (`materialise`) before it asks the worker to
   restart. If the file was `Created` or `Changed`, it restarts the tasks
   (`restart`, as `provision` does); otherwise it restarts failed parts
   (`restart_failed`, as today). A credential that does not resolve answers 422
   with the existing fixed sentence (`secret_error`), and the restart is not
   sent.

## Anchors (verified at `9995e3087`)

- `rust/crates/lakehouse-api/src/cdc_lifecycle.rs`:
  - `provision` at 91.
  - Restart-on-`Changed` at 150.
  - `restart_if_failed` at 167.
  - `restart_capture` at 186.
  - `reconcile_at_start` at 374.
  - `reconcile_once` at 394.
  - `secret_error` at 49.
- `rust/crates/lakehouse-api/src/cdc_secrets.rs`: `WriteOutcome` at 51,
  `materialise` at 166.
- `rust/crates/lakehouse-api/src/kafka_connect.rs`:
  - `ConnectError` at 85 and `From<ConnectError> for ApiError` at 104.
  - `restart` at about 404.
  - `restart_failed` at 421.
  - Timeouts at 65–76.
- Spawned from `rust/crates/lakehouse-api/src/lib.rs:254`.
- Test harness to copy: `routes/connector_runs.rs` tests (`#[sqlx::test]` +
  `wiremock` + `harness_with(&pool, &[("KAFKA_CONNECT_URL", ...)])`, for
  example `pausing_and_resuming_follow_into_kafka_connect_and_a_refusal_undoes_the_pause`
  at about 1520). The secrets directory is
  `Config::cdc_secrets_dir` (`config.rs:523`); point it at a temp dir in tests.

## Tasks

### Task 1: split the start-up pass (decisions 1–4)

In `cdc_lifecycle.rs`:

- Split `provision` so that writing the file and talking to the worker can be
  called separately. Keep `provision`'s behaviour for saves unchanged.
- Rewrite `reconcile_at_start` / `reconcile_once` so that:
  - The files phase runs once.
  - The worker phase goes over every connector and carries on past a
    connector's `TimedOut` / `Rejected` / `Unprocessable`.
  - Only `Unavailable` retries the worker phase, on the schedule of decision 3.
  - A `Created` file at start leads to `restart` (decision 4).
- Keep the log lines' wording ("change-capture start-up pass will retry",
  "... gave up; saving a change-capture connector again heals it") and add the
  connector id to the per-connector warning.

Module and function docs explain the order and why (principle 1), citing
`SRC-72` and the 2026-12-17 staging evidence in one sentence.

Acceptance, all as tests in the crate (`#[sqlx::test]` + `wiremock`):

- Three change-capture connectors; the worker answers the second one's `PUT`
  only after a delay longer than the test's source-dial timeout (or with a
  timeout the client classifies as `TimedOut`). After the pass, all three files
  exist, and the third connector's `PUT` was received.
- The worker refuses connections (no server at the URL) for the first
  attempts and then answers. The files are written before the first worker
  call, and the pass finishes once the worker answers. Use a schedule the test
  can shorten: make the waits a parameter, not a constant read inside the
  loop.
- A connector whose file did not exist before the pass gets `POST
  /connectors/<name>/restart?includeTasks=true&onlyFailed=false` once. A
  connector whose file already held the same value gets no such call.

### Task 2: Restart capture writes the file first (decision 5)

In `cdc_lifecycle::restart_capture`, write the file through
`CdcSecretStore::materialise` before the worker call, then restart as decision
5 says.

Acceptance, as tests next to the existing restart tests in
`routes/connector_runs.rs`:

- With the file missing, `POST /api/connectors/{id}/change-capture/restart`
  writes it and the worker gets the full `restart` (`onlyFailed=false`); the
  answer is 200.
- With the file present and unchanged, the worker gets `onlyFailed=true` as
  today.
- With a credential that does not resolve, the answer is 422 with the fixed
  sentence and the worker gets no restart call.

The existing restart tests stay as they are (rule 2). If one of them must
change because its expectation was the old behaviour, say why in the commit.

### Task 3: docs

- `docs/core/features/databases-and-change-capture.md`: in the failed-capture
  part, one paragraph saying that after a restart of the host the API writes
  every connector's password file before it talks to `Kafka Connect`, and that
  Restart capture also writes it.
- `docs/core/BACKLOG.md`: the `SRC-72` row (In Progress) is added by the
  planner in the plan commit; the developer does not edit it.

## Verification (CI only)

Owner rule: no `cargo build`, `check`, `clippy` or `test` on the VM. The
developer runs `cd rust && cargo fmt --check` only and pushes; GitHub CI runs
the full Rust block (clippy `-D warnings`, nextest partitions, doc tests,
`Repo lints`). The handoff quotes `cargo fmt --check` and says *not verified
locally* for the rest, with the reason.

## Out of scope

- Why the staging VM rebooted, and the `conn-test-sql-server-cdc-mwkdy8x4`
  credential that does not resolve (an old test connector, logged and skipped
  as designed).
- A periodic (not only at start) check that every file exists. If the files
  phase at start is reliable, a later loss needs a host restart, which runs the
  pass again.
- The badge flicker seen on 2026-12-16 09:30 and 09:39 UTC (unhealthy for one
  poll while the capture ran). It needs its own look, so it is not part of
  this change.

## PR

One PR, title `SRC-72 fix(cdc): after a restart every change-capture connector gets its password file back`.
Opened by the planner as People62 after review.

## Handoff

Developer (non-Opus), branch `fix/src-72-cdc-start-pass`, one commit per task:

- `45c3e0443` Task 1. `cdc_lifecycle.rs`: `provision` split into `prepare`
  (registry + password file, no worker) and `start_in_worker` (`PUT`, restart);
  saves unchanged. The start-up pass is now `reconcile_at_start` ->
  `reconcile_with(state, client, waits)` -> `reconcile_attempt`: the files phase
  (`write_password_files`) runs once, the worker phase goes over every
  connector, `TimedOut`/`Rejected`/other non-`Unavailable` errors are logged with
  the connector id and the pass goes on, only `Unavailable` retries the worker
  phase (connectors already taken are not sent again). `start_up_waits()` is
  10, 20, 40 s then 60 s until the sum reaches 600 s; `reconcile_with` takes the
  waits as a slice so tests use milliseconds. A `Created` file at start restarts
  its connector. `kafka_connect.rs`: `with_timeouts` is now `pub(crate)` so a
  test can use a short source-dial time. Three `#[sqlx::test]` + `wiremock`
  tests in `cdc_lifecycle.rs`.
- `4425719d5` Task 2. `restart_capture` writes the file (`materialise`) first;
  `Created`/`Changed` -> `restart`, `Unchanged` -> `restart_failed`; an
  unresolved credential is 422 via `secret_error` and nothing is sent. The
  existing test `restarting_a_capture_restarts_only_what_failed_and_says_why_it_cannot`
  keeps every assertion; only its setup changed (`give_password`,
  `with_password`, `CDC_SECRETS_DIR`), because the route now needs a resolvable
  credential. Two new tests in `routes/connector_runs.rs`.
- `f0418d7ec` Task 3. One bullet in the failed-capture part of
  `docs/core/features/databases-and-change-capture.md`. BACKLOG not touched.

Commands run:

- `cd rust && cargo fmt --check` -> clean (after `cargo fmt`, which changed only
  the files above).

*Not verified locally (owner rule: CI only):* `cargo clippy`, `cargo test` /
`nextest`, doc tests, `Repo lints`. The code was written without compiling, so
CI is the first compile.

Notes for the reviewer:

- The plan's timeout test ("answers only after a delay longer than the test's
  source-dial timeout") is built with `KafkaConnectClient::with_timeouts` (300 ms
  source-dial time) against a mock that delays 3 s, which the client classifies as
  `TimedOut`.
- The worker-down test uses a mock that answers 503 twice (`Unavailable`)
  instead of a closed port, so the same server can start answering. It also
  records, inside the responder, whether the password file existed at each call.
- No mismatch with the plan found.

## Review

### Round 1 (planner, 2026-12-17, head `24a228f80`)

No `BLOCKER`, no `SHOULD-FIX`.

- Decisions 1–4: `prepare` (registry plus file) and `start_in_worker` (`PUT`,
  restart) split `provision` without changing a save. A save passes
  `restart_created = false`, as before. `reconcile_attempt` writes the files
  once (`pending` stays `None` only until the files phase succeeded), sends each
  connector, and carries on past any error but `Unavailable`. Connectors the
  worker took are not sent again on a retry. Waits are 10, 20, 40, then 60 s up
  to 610 s, given as a slice so the tests use milliseconds.
- Decision 5: `restart_capture` writes the file before the worker call.
  `Created`/`Changed` send the full restart, `Unchanged` sends `onlyFailed=true`,
  and an unresolved credential answers 422 through `secret_error` with nothing
  sent.
- Rule 2: the setup of the existing test
  `restarting_a_capture_restarts_only_what_failed_and_says_why_it_cannot` gained
  a resolvable credential and a secrets directory, which the new behaviour
  needs. None of its assertions changed; the commit body says why.
- Signatures checked against the tree: `EnvSecretResolver::with_map`,
  `Config::from_map`, `AppState::connector_secret_resolver`,
  `CreateConnectorInput`, `classify_http_status` (503 gives `Unavailable`, which
  the boot test relies on), and `tempfile` and `wiremock` in the crate's
  dev-dependencies.
- `cd rust && cargo fmt --check`: clean (planner, this head). Clippy and tests:
  *not verified locally* (owner rule: GitHub CI only); CI on the PR is the
  check.
