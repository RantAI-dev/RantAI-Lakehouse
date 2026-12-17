# SRC-71 and DATA-76: an alert links to the console by its full address; a re-upload suggests the earlier table

Backlog `SRC-71` (P2) and `DATA-76` (P3). QA `LH-SRC-7-09` (Minor, retest
2026-11-13) and `LH-DATA-9-08` (Minor, retest 2026-11-06). Planner: Opus,
2026-12-17. Base: `origin/main` `9995e3087`. Anchors verified at that commit.
One branch, one PR: `fix/group-d-alert-link-reupload-name`.

## The findings

1. `LH-SRC-7-09`: an alert reads "Connector qa_src6_kafka (conn-…) run da9a05fc-… failed.
   View: /connectors/conn-…". The link is a path only. In an email or a webhook
   message there is no page to resolve it against, so it cannot be opened.
2. `LH-DATA-9-08`: on a second upload of the same file, the Check and Table steps
   say "This file was uploaded before … It was loaded into qa_upload_a." But the Table
   step's name field is filled with `q9_file_a` (from the file name), not with
   `qa_upload_a`. The person has to type the earlier table's name again.

## Decisions (planner; no number here needs the owner's signature)

- **D1. One address, the one the deployment already has.** The link is
  `<console public URL><path>`. The console public URL is the effective value of
  `CONSOLE_PUBLIC_URL`: the environment's value, or else the one saved in the console
  (Settings → Email). That is `runtime_settings::email(state).await.console_public_url`
  (`rust/crates/lakehouse-api/src/runtime_settings.rs:399`, `:541-547`). Using that value
  means no new configuration key. It is never taken from a request, so a caller cannot
  put a link of their choosing in someone else's email (the same reason as
  `report_runner.rs:1208-1211`).
- **D2. Unset means today's relative path, unchanged.** When no public URL is set, the
  alert keeps `View: /connectors/<id>` as it reads now. We do not invent a host
  (principle 2). The docs say that the link is relative until the address is set.
- **D3. Every alert text with a console path, not only the connector one.** The same
  defect is in every site below; fixing one and leaving the rest would be the
  duplicated-guard finding (rule 4). One helper builds the link, and every site calls
  it.
- **D4. The pipeline alerts in `lakehouse-alerts` get the base as a parameter.**
  `lakehouse-alerts` has no `AppState`. Each `evaluate_pipeline_*` function that writes
  a link takes `console_base: Option<&str>`, and its caller in `lakehouse-api` passes the
  effective value. The helper lives in `lakehouse-alerts` (it is the lower crate) and is
  `pub`.
- **D5. The path's own characters are kept as they are.** Ids in these paths are
  server-made (`conn-…`, pipeline ids, upload ids). Do not percent-encode them; this
  matches today's text byte for byte after the base.
- **D6. A re-upload's table name is the earlier upload's table.** When the API says
  the file was uploaded before (`duplicateOf`) and that upload has a `bronzeTable`, the
  name field starts with that table. Otherwise it starts with the name made from the file
  name, as today. The person can still change it. The load mode stays `replace`, the
  current default, and the notice already warns about "Add to its rows".
- **D7. Out of scope.** The notice showing on the File step (a note in the QA record,
  not a finding). Changing how `report_runner::dashboard_link` reads the address (it
  reads only the environment; that is its own item if wanted). Any new setting or
  migration.

## Anchors (at `9995e3087`)

Connector and file alerts (`lakehouse-api`):

- `rust/crates/lakehouse-api/src/routes/load_alerts.rs:606` and `:648`:
  `let link = format!("/connectors/{}", connector.id);`, used at `:616`, `:651`, `:670`, `:694`.
- `rust/crates/lakehouse-api/src/routes/load_alerts.rs:762`: a file's failed load,
  `View: /connectors/upload?id={}`.
- `rust/crates/lakehouse-api/src/capture_lag.rs:280-296`: three CDC lag texts,
  `View: /connectors/{connector_id}`.
- `rust/crates/lakehouse-api/src/routes/schema_changes.rs:564`, `:614`: schema-change
  texts, `View: /connectors/{connector_id}`.
- `rust/crates/lakehouse-api/src/routes/quality_incidents.rs:106`:
  `View: /governance/data-quality`.

Pipeline alerts (`lakehouse-alerts`, called from `lakehouse-api`):

- `rust/crates/lakehouse-alerts/src/lib.rs:2542` `evaluate_pipeline_late` (text at `:2577`),
  `:2690` `evaluate_pipeline_slow` (`:2706`), `:2734` `evaluate_pipeline_volume_drop`
  (`:2746`), `evaluate_pipeline_behind_target` (`:2786`), `:3069`
  `evaluate_pipeline_failure` (`:3091`). The comment at `:3082-3085` says the link is
  relative because no base URL exists. That is no longer true; replace the comment.
- Callers: `rust/crates/lakehouse-api/src/routes/pipelines.rs:2852`, `:3088`, and the
  callers of the late, slow and behind-target functions (find them with grep; there may
  be callers outside `lakehouse-api`, for example a sensor. If a caller has no way to
  know the base, it passes `None` and the reason goes in a comment).

The upload page:

- `src/features/connectors/upload-file-page.tsx:169-172`:
  `setTableName(suggestTableName(stored.originalFilename))` right after
  `setDuplicate(duplicateOf ?? null)`.
- `:80-82`: the initial state for a page opened with `?id=`. It already prefers
  `initial.bronzeTable`; a page opened that way has no `duplicateOf`, so it stays as it
  is.
- The test file is `src/features/connectors/upload-file-page.test.tsx`.

## Tasks (one commit each, in this order)

1. **`lakehouse-alerts`: the link helper and the pipeline alerts.**
   - Add `pub fn console_link(base: Option<&str>, path: &str) -> String`. With
     `Some(base)` it returns `base` with any trailing `/` trimmed, followed by `path`
     (which starts with `/`). With `None` it returns `path`.
   - Add the `console_base: Option<&str>` parameter to the five `evaluate_pipeline_*`
     functions above, and build each `View:` link with the helper.
   - Update the unit tests in the crate: the existing texts keep passing with `None`.
     Add one test with a base (`https://lakehouse.example.com`) that asserts
     `View: https://lakehouse.example.com/pipelines/pl-orders` in the delivered body, and
     a unit test of the helper itself (trailing `/`, and `None`).
   - Acceptance: the crate's tests pass in CI; no text changes when the base is `None`.
2. **`lakehouse-api`: every connector, file, CDC, schema-change and quality alert, plus
   the pipeline callers.**
   - Read the effective public URL once per delivery with
     `runtime_settings::email(state).await.console_public_url`, and build each link above
     with `lakehouse_alerts::console_link`.
   - Pass the value to the `evaluate_pipeline_*` callers.
   - `capture_lag.rs` texts are built in a function. If it is a pure function, add the
     base as a parameter and keep its tests (`:477-482`, `:560`) on `None`, plus one test
     with a base.
   - Add one route-level test in the existing load-alerts tests: with
     `CONSOLE_PUBLIC_URL=https://lakehouse.example.com`, a failed connector run's alert
     text holds `View: https://lakehouse.example.com/connectors/<id>`. With it unset, the
     text holds `View: /connectors/<id>` (today's text, so the old assertions stay).
   - Acceptance: `cargo test -p lakehouse-api` and the workspace clippy pass in CI;
     `tests/sec11_guard.rs` still passes (no error text added to any response).
3. **Console: a re-upload starts with the earlier table's name.**
   - In `changeStep`, set the name to `duplicateOf?.bronzeTable` when it is a non-empty
     string, else to `suggestTableName(stored.originalFilename)`. Keep `setNameTyped(false)`
     so the name is still looked up at once (`DATA-47`).
   - Add a test in `upload-file-page.test.tsx`: an accepted file whose result carries
     `duplicateOf` with `bronzeTable: "qa_upload_a"` shows `qa_upload_a` in the name field on
     the Table step. A `duplicateOf` without a `bronzeTable` still shows the suggested name.
   - Acceptance: `bun run typecheck`, `bun run lint`, `bun run test` pass in CI.

## Verification

**No builds on this VM** (owner rule). No cargo build, check, clippy or test, no bun
test, no pytest locally. The developer may run only `git` and read files. CI on the
pull request is the verification. The handoff quotes the CI run id and the job results,
and says *not verified locally* for each check, per rule 7.

## Retest on staging (planner, after merge and deploy)

- `LH-SRC-7-09`:
  1. Set the public URL in the console (Settings → Email), so no env file changes are
     needed and a deploy does not wipe it.
  2. Make a connector run fail (the QA wrong-password connectors fail by design).
  3. Read the alert in the console. It must say `View: <public URL>/connectors/<id>`.
- `LH-DATA-9-08`: upload a file that was uploaded and loaded before. The Table step's
  name field must hold the earlier table.

## Review

Round 1 (planner, Opus, 2026-12-17, head `1be1ad30e`). Read only; CI on PR #863 is the
build and test run. No open `BLOCKER` or `SHOULD-FIX`; review closed.

- **Nit (accepted).** `docs/CONFIGURATION.md:59`: the default column of
  `CONSOLE_PUBLIC_URL` still says "unset (the email has no link)"; alerts now carry the
  bare path when it is unset. Fix with the next docs change.
- **Nit (pre-existing, not this PR).** `lakehouse-notify` puts alert text in the email's
  `<pre>` without HTML-escaping it. The saved console address is only checked for an
  `http(s)://` start, so an admin with `settings:write` could save markup that reaches
  alert emails; connector names already reach the same `<pre>` unescaped. Candidate
  backlog item ("escape alert text in email HTML").

Checked and correct: every alert in the plan (connector success/failure/repeated/
disabled, file failure, CDC lag, both schema-change texts, data quality, the five
pipeline alerts) builds its link through the helper; the base comes only from server
config (env or the saved Settings value), never from a request; trailing `/` is trimmed
and paths start with `/`; text is byte-identical when unset; the `sec11_guard` allowlist
entry only follows the changed line; DATA-76 prefills `duplicateOf.bronzeTable`, keeps
the field editable and leaves first uploads unchanged, with tests for both cases.

Staging retest (planner, 2026-12-17, build `e43a0c72`, after merge as #863): `LH-SRC-7-09` Pass (alert of run `8a5b3159` links to the full connector address, which opens); `LH-DATA-9-08` Pass (re-upload starts with `qa9_08_reup_1217`). Found during it: `DATA-77`.

## Handoff

Developer: Sonnet 5.5, 2026-12-17. Branch `fix/group-d-alert-link-reupload-name`, base `9995e3087`.

**Nothing was built or tested locally (owner rule: no cargo, bun, pytest or prettier on
this machine). Every check below is *not verified locally*; CI on the PR must verify
`cargo fmt --check`, `clippy -D warnings`, `cargo nextest`/`cargo test`, `bun run typecheck`,
`bun run lint`, `bun run test`.** The Rust was written by hand to the 100-column rustfmt
width; a formatting difference would show as a `cargo fmt --check` failure in CI.

Commits:

1. `a8d02f1f5` SRC-71 fix(alerts): pipeline alert links take the console's full address
2. `e9af112e7` SRC-71 fix(alerts): connector, file, CDC, schema and quality alerts link by the console's full address
3. `45b077c39` DATA-76 fix(uploads): a re-upload's Table step starts with the earlier table's name

The workspace does not compile at commit 1 alone (its callers are in commit 2); it is meant
to be read and verified at the final commit.

Files changed:

- `rust/crates/lakehouse-alerts/src/lib.rs`: new `pub fn console_link(base, path)`; a
  `console_base: Option<&str>` last parameter on `evaluate_pipeline_late`, `_slow`,
  `_volume_drop`, `_behind_target`, `_failure`; the stale "no console base URL" comment
  replaced; all existing tests pass `None`; new tests for the helper and for a delivered
  body with a base (trailing `/` trimmed).
- `rust/crates/lakehouse-api/src/runtime_settings.rs`: new `console_base(state)` and
  `console_link(state, path)` (effective `CONSOLE_PUBLIC_URL`, never from a request).
- `rust/crates/lakehouse-api/src/routes/load_alerts.rs`: connector success/failure/repeated/
  disabled links and the upload-failure link; one new route-level test with
  `CONSOLE_PUBLIC_URL` set; the existing test now asserts `View: /connectors/...` (unset).
- `rust/crates/lakehouse-api/src/capture_lag.rs`: `crossed_text` and `back_under_text` take
  `console_base`; tests on `None` plus one with a base.
- `rust/crates/lakehouse-api/src/routes/capture_lag.rs`: reads the base, passes it.
- `rust/crates/lakehouse-api/src/routes/schema_changes.rs`: both schema-change texts.
- `rust/crates/lakehouse-api/src/routes/quality_incidents.rs`: the data-quality link.
- `rust/crates/lakehouse-api/tests/sec11_guard.rs`: the `ALLOWED` substring for the
  quality-incident line follows the changed line (a stale entry fails that test).
- `rust/crates/lakehouse-api/src/routes/alerts.rs`: `evaluate_late_pass` takes
  `console_base` (ninth parameter, so `#[allow(clippy::too_many_arguments, reason = ...)]`,
  limit in `clippy.toml` is 8); its three test callers pass `None`.
- `rust/crates/lakehouse-api/src/routes/authored_pipelines.rs`, `routes/pipelines.rs`: pass
  the base to `evaluate_pipeline_behind_target`, `_failure`, `_slow`, `_volume_drop`.
- `src/features/connectors/upload-file-page.tsx`, `upload-file-page.test.tsx`: D6 and two tests.

Callers updated (grep over the whole repo; no callers outside `lakehouse-api` and the
crate's own tests): `evaluate_pipeline_late` (`routes/alerts.rs` in `evaluate_late_pass`),
`evaluate_pipeline_behind_target` (`routes/authored_pipelines.rs`), `evaluate_pipeline_failure`,
`_slow`, `_volume_drop` (`routes/pipelines.rs`), `evaluate_late_pass` (`routes/alerts.rs`,
one production call, three tests), `crossed_text` / `back_under_text` (`routes/capture_lag.rs`
and the tests in `capture_lag.rs`), and all `lakehouse-alerts` tests.

Not done / for the reviewer: the docs sentence "the link is relative until the address is set"
(D2) is not written; no feature page was touched. `report_runner::dashboard_link` untouched (D7).
Not verified: that `routes/pipelines.rs` callers' `state` is `AppState`-derefable at the new
`console_base(&state)` call (mirrors the adjacent `runtime_settings::email(&state)` calls).
