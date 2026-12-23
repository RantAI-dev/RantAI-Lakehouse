# SRC-82, SRC-83, SRC-84: a refused certificate is not "unreachable"; the run-alerts notice is on the page people open

Planner and reviewer: Claude Opus. Developer: a non-Opus agent. Anchors
checked at `1df41851d`. One branch
(`fix/src-82-certificate-not-unreachable`), one PR. The product owner asked
on 2026-12-23 for the open QA findings to be fixed until the cases pass.

## Findings

- **SRC-82** (QA `LH-SRC-4-18`, `TC-1690`, both 2026-12-23, Minor). An
  Oracle source whose certificate has another DN, and a SQL Server source
  dialled by IP whose certificate names a host, are reported as "The source
  could not be reached". The source was reached; its certificate was refused.
  The operator looks for a network problem, and the run retries for 21
  minutes although the answer cannot change.
- **SRC-83** (QA `LH-SRC-7-11`, 2026-12-23, Minor). With
  `PIPELINE_RUN_TOKEN` unset, "Run alerts are not being reported" is shown
  only on the Rules & Digests tab. `/alerts` opens on Active Incidents, which
  says nothing.

- **SRC-84** (QA `TC-1690`, 2026-12-23, Minor). A connector created without
  saved connection settings (`adapter` NULL) answers a connection test with
  "This build cannot test a \"Zendesk\" connector: no live-dial
  implementation exists for this connector type yet." That is false: once its
  settings are saved the same connector is tested.

## Why (SRC-82)

`ingest_errors.classify` lets the outermost exception decide.
`python-oracledb` wraps the certificate failure (`DPY-6002`, or an
`ssl.SSLCertVerificationError`) in `DPY-6005`, which is in
`_ORACLE_UNREACHABLE`. The ODBC driver uses SQLSTATE `08001` for a refused
certificate and for a server that is down (`_classify_driver`, `pyodbc`).
There is no word for "the certificate was refused" in the run classes.
Discovery has one (`tls_failed`, `SRC-49`), but `_FROM_INGEST`
(`discover.py`) never yields it.

## Decisions

1. A new run class `tls_failed`, the word discovery already uses. **Not
   retried.** Run log, alert and `CLASS_PHRASES` say "the source's
   certificate could not be verified"; the console label is "The source's
   certificate could not be verified".
2. It is given only for a **certificate verification** failure. Any other TLS
   error (a reset or an EOF during the handshake) keeps today's class: it can
   be transient.
3. It is searched for in the whole chain, after the credential refusal and
   before the outermost-wins loop, because the driver's wrapper hides it.
4. How it is recognised, by type and code first:
   - `ssl.SSLCertVerificationError` anywhere in the chain;
   - `oracledb` `full_code == "DPY-6002"`;
   - `pyodbc`: SQLSTATE `08001` **and** the fixed OpenSSL wording
     `certificate verify failed` in the message;
   - `psycopg2` with no SQLSTATE: the fixed libpq/OpenSSL wordings
     `certificate verify failed` or `server certificate for`.
   The two wording reads follow the `_PG_REFUSAL_WORDING` precedent: read
   there and nowhere else, never logged or returned. Say why at the site.
   Object storage (`botocore` `SSLError`) stays as it is unless the chain
   holds an `ssl.SSLCertVerificationError`.
5. Discovery maps `ingest_errors.TLS_FAILED` to its own `TLS_FAILED`. The
   connection test of an orchestrator-tested connector then says "Oracle
   connection failed: TLS error" (`connector_probe.rs`, already there).
6. SRC-83: `AlertsView` (`src/features/alerts/alerts-view.tsx`) reads the
   status and shows the existing `RunAlertsNotice` once, above the tabs, so
   both tabs have it. It is removed from the rules page body. Same text. A
   status that cannot be read shows no notice, as today.
7. SRC-84: in `probe_by_kind` (`connector_probe.rs`, the `adapter` NULL
   fallback), the last arm answers, through `Outcome::not_testable_with`:
   "This connector has no saved connection settings to test. Save its
   connection settings, then test again." only when `info.adapter` is `None`.
   An adapter word this build does not know keeps `Outcome::unsupported`. The
   Postgres and S3 arms do not change.

## Tasks

1. **Rust and migration.** `ErrorClass::TlsFailed` in
   `lakehouse-store/src/connector_run.rs` (`as_str`, `parse`, `phrase`; not in
   `is_transient`), the doc comment, the store tests that list every class,
   and the next free migration number (`0178` at `1df41851d`; check
   `origin/main` and open PRs) copying the shape of `0165` with its exact
   list plus `tls_failed`. Update every exhaustive match and list you find
   by grep. *Check:* `cargo fmt --check`; the rest is CI's (no cargo build,
   clippy or test on this machine).
2. **Dagster.** Decisions 1 to 5 in `ingest_errors.py` and `discover.py`, and
   the comment above `_FROM_INGEST`. *Check:* unit tests: a real
   `oracledb` `DPY-6005` with a `DPY-6002` cause and with an
   `ssl.SSLCertVerificationError` cause are `tls_failed`, not retried; plain
   `DPY-6005` stays `unreachable`, retried; `pyodbc` `08001` with
   `[08001] [Microsoft][ODBC Driver 18 for SQL Server]SSL Provider: [error:0A000086:SSL routines::certificate verify failed:subject name does not match host name] (-1) (SQLDriverConnect)`
   is `tls_failed`, `08001` "Unable to connect" stays `unreachable`; a
   refused login still wins; `ssl.SSLEOFError` is not `tls_failed`;
   `classify_discovery` gives `tls_failed`; `test_adapters_oracle.py`'s
   wrong-DN case, if it can run without a network, is classified too.
3. **Console.** `AttemptErrorClass`, `ERROR_CLASS_LABEL` (not in
   `RETRIED_CLASSES`), and decision 6. *Check:* panel test for the label; an
   `alerts-view` test that the notice shows on both tabs when
   `runEventsConfigured` is `false`, exactly once, and not when `true` or
   unreadable.
4. **Docs.** `docs/core/features/load-failure-alerts.md` (checklist row 12:
   the notice is above both tabs); the page that lists the retried classes, if
   one does; `docs/core/features/databases-and-change-capture.md`: a SQL
   Server source dialled by IP needs a certificate naming that IP the way the
   driver accepts, so use the host name in the certificate; the connection
   test can pass where the load is refused.
5. **SRC-84** (added 2026-12-23 after tasks 1 to 4 were handed out; built by a
   separate developer run). Decision 7. *Check:* a unit test for `adapter`
   NULL with a business-app kind, one for an unknown adapter word, and every
   existing test or doc comment that quotes the old sentence for a NULL
   adapter (`tests/connector_secret_rotate.rs` relies on "no dial", not on the
   text; confirm). The console shows the message as is.

## Out of scope

Making the SQL Server connection test check the certificate exactly as the
ODBC driver does. Renaming discovery's "TLS error" wording.

## QA after deploy

`LH-SRC-4-18`: an Oracle source with a refused certificate: Test says "TLS
error", a run says the certificate could not be verified, after one attempt.
`LH-SRC-7-11`: with the token unset, `/alerts` shows the notice on both tabs.

### Result (staging, build `401fcf21`, 2026-12-23)

- `SRC-82`, Oracle through a TLS proxy with an untrusted certificate: Test
  answers `tls_failed`, "The TLS handshake with the source failed."; the run
  says "the source's certificate could not be verified", one attempt, 9 s.
  Before the fix the same connector took four attempts and 21 minutes.
- `SRC-82`, SQL Server: a stand-in that speaks TDS up to the TLS handshake,
  with a self-signed certificate. Staging's real ODBC driver refused it and
  the run ended after one attempt with the same sentence, on three runs. A
  source that is really off still says "could not be reached" and retries.
- `SRC-83`: the notice shows on both tabs when `runEventsConfigured` is false
  and on neither when true. The false answer was set in the browser; the
  token on the staging API was not unset.
- `SRC-84`: Zendesk, Confluence, SharePoint and Dynamics 365 without saved
  settings answer the new sentence.
- Not retested on staging: PostgreSQL with a refused certificate, and an
  Oracle certificate that is trusted but has another DN (unit test only).
- Seen once, not explained: one run request on the SQL Server stand-in
  answered without a run id although the run was created. It did not repeat.

## Review

Round 1, 2026-12-23, planner, on `03fadaa50`. No BLOCKER.

- **SHOULD-FIX 1** (`ingest_errors.classify`). The certificate search walks
  the whole chain before the product's own types are read, so a certificate
  failure at one of the product's own services (`ApiUnreachable`,
  `StoreUnreachable`, `schema_observer.ObservationUnreachable`, also when
  raised `from None`, because `_chain` follows `__context__`) is `tls_failed`,
  "the source's certificate", and is no longer retried. Checked by running it:
  both `ApiUnreachable` and `StoreUnreachable` over an
  `ssl.SSLCertVerificationError` give `tls_failed`. They must stay
  `api_unreachable`, retried: a chain holding one of these three types is not
  about the source's certificate. Test each of the three.
- **SHOULD-FIX 2** (`routes/connectors.rs`, the secret rotation's 422). With
  SRC-84 the sentence reads "type cannot be probed by this build, ...: This
  connector has no saved connection settings to test", which contradicts
  itself. Say "connector {id} cannot be tested, so a secret rotation cannot be
  verified and was NOT applied: {message}", correct the comment above it, and
  the assertion in `tests/connector_secret_rotate.rs`.

Round 2, 2026-12-23, on `62ea1cc48`. Both closed: `dc684bfd7` (SHOULD-FIX 1;
six cases, `from error` and `from None`) and `62ea1cc48` (SHOULD-FIX 2). No
open finding. Rust is compiled for the first time by the PR's CI.

## Handoff

Developer, 2026-12-23. Tasks 1 to 4. Task 5 (`SRC-84`) and the review fixes
(`dc684bfd7`, `62ea1cc48`) were committed to this worktree by others while the
checks below ran; this entry does not report on them.

Commits:

- `ca4c02113` task 1: `ErrorClass::TlsFailed`, migration `0178`, a store test.
- `cfe593328` task 2: `ingest_errors.py`, `discover.py`, tests.
- `a793e13d7` task 3: the label, the notice above the alert tabs, tests.
- `03fadaa50` task 4: the three feature pages.

Checks:

- `cd dagster && ~/.cache/rantai-dagster-venv/bin/python -B -m pytest dispar_orchestrate -v -p no:cacheprovider`
  (dlt and Dagster telemetry off): **3108 passed, 1 skipped** in 25 min, on the
  code of `03fadaa50`.
- After `dc684bfd7`, on `a971a7184`: `pytest` on `test_ingest_errors.py`,
  `test_adapters_oracle.py`, `test_discover.py`: **202 passed**.
- `bun run typecheck`: clean. `bun run lint`: 0 errors, 14 warnings.
  `bun run test`: **6001 pass, 1 skip, 0 fail** (522 files). `node_modules` was a
  temporary symlink to a sibling worktree with the same `bun.lock`; removed.
- `ops/lint/check_intra_package_imports.py`, `check_bare_iceberg_count.py`: OK.
- `cargo fmt --check` on `a971a7184`: clean.

Not verified:

- **Rust is not compiled or tested** (machine rule): the new store test and
  migration `0178` are first checked by CI.
- No compose change, so no `docker compose` check.
- A real SQL Server or PostgreSQL certificate refusal: the `pyodbc` and
  `psycopg2` cases are built error objects (`libodbc` is not on this machine).
  The Oracle cases are the real driver against a loopback TLS server, for both
  another DN (`DPY-6005` over `DPY-6002`) and an untrusted issuer (`DPY-6005`
  over `ssl.SSLCertVerificationError`).
- An earlier full `pytest` run, stopped by me because it looked hung (it was
  slow), printed one `F` that I did not identify. The complete run had none.

Against the plan: no mismatch in tasks 1 to 4. No existing store test lists
every class, so task 1 adds its own test. Migration `0178` was free on
`origin/main` and in the open PRs.
