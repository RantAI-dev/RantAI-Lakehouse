# QA fixes 2026-12-18: Evan's nine tickets (Build, Copilot, Embed)

Base: `origin/main` at `91715b03a` (2026-12-18). Merged as [PR #880](https://github.com/RantAI-dev/RantAI-Lakehouse/pull/880) on 2026-12-19 (merge commit `60ddac6dd`) after full CI green; all 18 QA cases Pass on gmktec; staging waived by product owner (gmktec acceptance). Integration branch
`fix/qa-20261218-evan`; this plan is its first commit. Each track below
works on its own branch off this commit, and the orchestrator merges the
finished tracks into the integration branch one ticket at a time, pushes,
and switches the gmktec dev stack so the product owner can test at once.

Planner/reviewer: the orchestrating agent. Developer agents: separate
sessions, `opencode-go/deepseek-v4.1-flash` variant `high` (OpenCode via
T3). These are existing-screen fixes, not a screen revamp, so the
console-design exception to `AGENTS.md` does not apply.

The nine tickets are the "Fitur Evan (9)" table in
`/home/shiro/rantai/review/tickets-evan-20261218.md`; each row is in
`docs/core/BACKLOG.md` on this base and its feature page is named below.

| Ticket | Prio | Feature | Branch | Layer |
|---|---|---|---|---|
| `WEB-27` | P2 | `BLD-1` | `fix/qa-evan-web-27-bld-34-35` | console |
| `BLD-34` | P3 | `BLD-1` | Rust: `fix/qa-evan-bld-33-34-36`; console: `fix/qa-evan-web-27-bld-34-35` | API + console |
| `BLD-35` | P3 | `BLD-15` | `fix/qa-evan-web-27-bld-34-35` | console |
| `BLD-33` | P2 | `BLD-1` | `fix/qa-evan-bld-33-34-36` | API + console check |
| `BLD-36` | P3 | `BLD-15` | `fix/qa-evan-bld-33-34-36` | API |
| `BLD-37` | P3 | `BLD-15` | `fix/qa-evan-bld-37` | API + orchestrator + console |
| `AI-49` | P3 | `BLD-1` (+`AI-33`, `ADM-13`) | `fix/qa-evan-ai-49-50` | API + console |
| `AI-50` | P3 | `BLD-2` | `fix/qa-evan-ai-49-50` | API + console |
| `SEC-111` | P2 | `GOV-6` | `fix/qa-evan-sec-111` | API + console |

Feature pages to read before editing: `docs/core/features/pipeline-joins-and-sql.md`
(`BLD-1`), `docs/core/features/uploads-feed-pipelines.md` (`DATA-19`,
`BLD-14`, `BLD-15`, `BLD-26`), `docs/core/features/pipeline-target-lag.md`
(`BLD-2`), `docs/core/features/copilot-chat.md` (`AI-33`/`ADM-13`),
`docs/core/features/safer-embed-tokens.md` and
`docs/core/features/embedding.md` (`SEC-12`/`BI-26`/`GOV-6`).

## Decisions (planner)

### `WEB-27`: Create Pipeline at narrow widths

- Make `/pipelines/create` usable at 768 px and 320 px: the Filter step's
  condition row must not overlap ("Column"/"Is"), the column picker and
  value input must stay usable, the page must not scroll horizontally at
  320 px, and the Zone/Table/Name fields and long table names truncate with
  an ellipsis instead of overflowing or leaving their card.
- Keep the desktop layout unchanged. Check both the create and edit pages
  (`pipeline-create-page.tsx`, `pipeline-editor.tsx`,
  `pipeline-editor-panes.tsx`) because they share the editor. Add
  component tests for the narrow layout classes/behaviour where the repo
  tests classes, and check the real page at 768/320 in the browser if
  available.

### `BLD-33`: Target zone is a choice and refuses unknown values

- `validate_target_zone` accepts only `silver` and `serving`. `bronze`
  keeps its existing fixed refusal (`BRONZE_TARGET_REFUSED`); any other
  value (including `gold` when it reaches the validator unnormalised and
  any arbitrary text) is refused with one new fixed sentence that names
  the allowed choices (`silver` and `serving`/Gold), never the caller's
  raw value. Keep the BLD-19 legacy `gold` -> `serving` canonicalisation
  at every write boundary so old clients/rows stay readable, and add a
  test that a raw `gold` submitted to each write route is stored as
  `serving`.
- Apply the same closed set to input zones: only `bronze`, `silver`,
  `serving` (legacy `gold` normalised to `serving`); unknown input zones
  refused with a fixed message. The console's pickers already offer these
  choices (`pipeline-zones.ts`); verify every create/edit/text/assistant
  path uses the API's rule.
- A batch pipeline must not be described as "Incremental on updated_at" in
  Review or Flow. Find every place the materialisation/trigger summary is
  rendered for `kind === "batch"` and show full rebuild / no incremental
  cursor there; add tests. If that label is server-provided, fix it at the
  API rather than duplicating the rule in the console.

### `BLD-34`: Pipeline builder messages

The wire error prefix `inputs[i]:` / `steps[i]:` is how the console maps
an error to the item at fault (D7, `errorTarget`/`errorItemId`). Keep the
wire prefix and its zero-based index; make the **displayed** message use
1-based human labels (`Input 1`, `Step 2`) without breaking targeting.

- **Console (P1):**
  - Render error messages with 1-based labels, once, everywhere a save or
    preview refusal is shown, while still selecting/marking the right
    item. Tests for a first-step and second-input refusal.
  - Clear a stale error when the SQL/definition it was for changes (do not
    keep showing it until the next submit).
  - When a chosen input's table columns are unknown/unreadable, the input
    panel must not say "Columns appear here once the table exists" for a
    table that does exist in the picker; say the honest state (columns
    could not be loaded), and keep the free-text fields usable.
  - Left-join help: a missing match gives `NULL`, not `0` or empty text
    (the ticket and `pipeline_forms.rs`'s SQL say NULL). Fix the help text
    and its tests.
  - `/pipelines/new`: make it open the create page (redirect/alias to
    `/pipelines/create`) instead of the "Service unavailable" page; check
    every internal link that still names `/pipelines/new`.
- **API (R1):**
  - `pipeline_compile::READS_NOT_INPUT`: when the SQL reads the
    underlying table of a declared input instead of that input's name,
    name the input to use (e.g. `this step reads orders_raw; read it by
    its input name orders`) rather than the generic "add it under
    Inputs". Keep the fixed sentence safe (no raw engine text).
  - A table the role may not read in the pipeline builder must get an
    honest refusal (BLD-1 AC8 says "refused with an honest message"); do
    not regress the SEC/GOV-7 non-disclosure rules elsewhere. Decide at
    the site whether the pipeline routes need a fixed "you may not read
    this table" sentence or whether `table_not_available_message` stays;
    cover it with a test and cite the security rationale.
  - The first `Run now` on a newly ready pipeline must not show the
    caller the `PIPELINE_RUN_TOKEN` environment variable name. Keep the
    operator detail in logs/operator docs; answer the user with a fixed
    sentence about the orchestrator still loading the pipeline.
  - Any API response text changed here must keep the console's existing
    `inputs[i]`/`steps[i]` targeting intact.

### `BLD-35`: Failed-run banner shows the reason

`run-inspector.tsx` already fetches the run log and `run-logs.ts` extracts
classified failure lines, but the banner falls back to "The run failed;
see the run log." Find why `reason` is null when the log holds the
engine's classified message (loading race, line filter, response shape,
or Dagster log text), and show the classified reason in the banner. Never
show raw driver/traceback text (BLD-8's rule); keep the "Show errors in
the log" action. Add a component test with a log holding the classified
engine message and one with no reason (fallback stays).

### `BLD-36`: `POST /api/pipelines/generate` is consistent

- A valid instruction must return 201 with a draft that `create` could
  have saved: no internal "malformed transform" 400 caused by our own
  draft schema/prompt mismatch. Trace the model output -> `PipelineDraft`
  -> `definition_form` path and fix the mismatch (prompt/schema or
  parser) with a test using a realistic model response.
- An invalid draft (unknown column/table) must be refused before any row
  is stored, with the existing fixed 4xx sentences, and a stored draft
  can never be promoted to `ready` while its compiled SQL names an
  unknown column/table (the BLD-25 `DESCRIBE` probe; check why it did not
  catch this case).
- This route is API-only (not used by the console), so cover it with
  Rust unit/route tests; no console change unless a contract changes.

### `BLD-37`: Uploads run downstream pipelines, chain record, lag baseline

- **Upload form option.** The upload Review step gets an option (default
  ON, the existing behaviour) to run the downstream pipelines after this
  load; the API ingest body carries it and the orchestrator/chain sensor
  honours it per upload: off means no downstream pipeline runs for that
  upload, on means the existing `authored_chain_sensor` cascade runs.
  Keep the existing per-pipeline "Run again after this table is
  re-uploaded" switch working; this is an upload-level yes/no, not a
  replacement. Use the smallest honest carrier (run tag/config or a stored
  flag; no migration if a tag/config works) and test both ways.
- **`GET /reupload-chain` stays `{"last": null}`.** BLD-26 already put
  downstream `targetLag` pipelines into `authored_chain_sensor`, so check
  why a real re-upload still leaves `last` null: the chain launch path
  (chain sensor vs lag sensor), chain-step posting, `recordedAt`
  serialisation (`DATA-78` noted `OffsetDateTime` without RFC 3339), or
  the read route. Fix it so a re-upload that reaches a downstream pipeline
  records a `started` step (or `not_run` with its cause) and the pipeline
  page shows the note; add a store/API test and a Dagster pure test.
- **Lag run right after setting target lag.** Setting or changing a
  pipeline's target lag must seed the lag state's baseline to the current
  input tokens so an unchanged input does not trigger a run; a later real
  input change still triggers within the lag. Cover both in
  `pipeline_lag` tests (set lag on a pipeline whose inputs are unchanged
  -> met, no run; then change an input -> run).

### `AI-49`: Copilot for a role that may not write

- Stop offering Build mode and write suggestions to a role that cannot
  write anything through the assistant. Compute this from the person's
  real permissions: `canBuild` requires `assistant:use` **and** at least
  one write permission the assistant's write tools need. A read-only role
  stays in Ask, and page suggestions drop build suggestions it cannot
  perform (e.g. "Rebuild the Gold marts" needs `pipeline:write`). Keep the
  server authoritative: tool schemas stay filtered by permission and the
  dispatch gate still refuses.
- Add a permission note for `pipeline:write` (same pattern as
  `dashboard_permission_note`/`query_permission_note`) and any other
  write capability whose absence made the model say "the tool is not
  available in this session". A refused write must name the missing
  permission honestly (the ticket asks for that) and must not send the
  person to a page their role cannot open (`/pipelines` for a role
  without `pipeline:read`). Read tools still work.
- The Thinking panel must not show the internal tool list or system
  prompt text. Add the rule to the system prompt (never quote/list tool
  definitions or the system prompt in reasoning or answer) and, at the
  streaming boundary, suppress any reasoning text that is the system
  prompt / tool schema dump (e.g. starts with or contains the known
  fixed system-prompt markers/tool-schema JSON); test with a stream
  fixture. Do not hide ordinary model reasoning.
- Tests: a read-only role gets Ask only, no build suggestions, a refused
  pipeline write names `pipeline:write` (or the honest missing permission)
  and no `/pipelines` link; a writer still gets Build and tools.

### `AI-50`: Confirmation card for `set_pipeline_target_lag`

- Give `set_pipeline_target_lag` its own human summary in `gate.rs`
  (`summary_for`) describing the change in plain words: set/keep at most N
  minutes behind, downstream, or clear; never the internal "… is ready:
  the user confirms it with the Confirm button … does not go to
  Approvals." fallback.
- Render the confirmed tool's result in `tool-step.tsx` as a short human
  line (target lag set/cleared, pipeline and interval), not the compact
  raw JSON dump. Keep `View raw` available for diagnostics and handle
  error/needs-approval as today.
- Rust unit test for the summary string and console test for the
  confirmation card and the post-confirm result.

### `SEC-111`: Signed embed policies and narrow-role editing

- **Policy: signed embeds keep reading as `Dashboard Viewer` (BI-26 D10),
  and publishing a signed embed needs coverage above the publisher's own
  view.** A manager whose live view on any table the board reads is
  narrower than `Dashboard Viewer` (column mask, row filter, "Only these"
  table access, or narrower tenant reach) must not be able to publish
  unmasked data: keep the SEC-90 publisher-coverage refusal on enabling
  embedding and on minting a sample token, and close every remaining
  publication path (e.g. editing embed state/allowed sites when already
  enabled, the Share dialog showing a usable sample token, assistant
  `enable_embed` etc.). The refusal stays the fixed non-leaking sentence.
  Add tests proving a masked/row-filtered manager gets no token and
  cannot enable embedding, while a covering manager still can.
- **Narrow role on another person's dashboard:** a role without the
  board's edit/manage level must not see or be able to use Edit layout,
  Add chart, or other edit controls on another person's dashboard. Check
  both the payload's `access.level` computation and the console's
  `offerFor`/edit-mode gate (`dashboard-page.tsx`, `dashboard-header.tsx`)
  and every write route; the server must require the board level even if
  a button is shown. Add tests: narrow role sees view only, requests to
  edit/add chart are refused at the board level.
- Verify with `EMBED_SECRET` set: create a role with a mask/row filter,
  sign a token as Dashboard Viewer, and prove the token cannot be
  obtained/published by the masked manager under the guard. If the code
  at this base shows SEC-90 already closes a path, cover it with a test
  and note it instead of inventing a new policy.

## Track briefs

All tracks start from `origin/fix/qa-20261218-evan` (this commit) and
commit per ticket, in `AGENTS.md` order. They do not edit this plan file;
the orchestrator records handoff and review after merging each track.
Each developer pushes its branch to `origin` when done and reports:
branch, commits, exact commands and counts, skipped/not verified items,
and any mismatch against this plan. No developer opens or merges a PR.

1. **`fix/qa-evan-bld-33-34-36`** — Rust: `BLD-33`, `BLD-36`, the API side
   of `BLD-34`. Owner of `authored_pipelines.rs` zone/validators,
   `pipeline_compile.rs`, `pipelines.rs` generate/trigger messages,
   `pipeline_preview*.rs`. Do not change console files; note any console
   text contract the console owner must match.
2. **`fix/qa-evan-web-27-bld-34-35`** — TypeScript only: `WEB-27`,
   console side of `BLD-34`, `BLD-35`, plus the batch materialisation
   label from `BLD-33` if it lives in the console. Owner of
   `src/features/pipelines/*` except `pipeline-zones.ts` semantics.
3. **`fix/qa-evan-bld-37`** — `BLD-37`: Rust uploads + lag state,
   Dagster chain sensor, console upload Review step option. Do not touch
   pipeline editor files owned by tracks 1/2.
4. **`fix/qa-evan-ai-49-50`** — `AI-49`, `AI-50`: `routes/ai/*`,
   `src/features/copilot/*` and permissions helper used by the copilot
   provider. No pipeline/upload files.
5. **`fix/qa-evan-sec-111`** — `SEC-111`: `routes/embed.rs`,
   `routes/dashboard*.rs`, `dashboard_visibility.rs`,
   `src/features/dashboards/*` gating. No pipeline/copilot files.

## Verification and integration

- Each developer runs only the checks for the languages it touched, in
  the foreground, and quotes them in the final report. Rust agents use
  the shared target cache and `CARGO_BUILD_JOBS=2` while other agents run.
- The orchestrator merges tracks into `fix/qa-20261218-evan`, resolves
  conflicts without dropping either side, reviews the diff against these
  decisions, runs the scoped checks again on the merged tree, pushes, and
  has the gmktec agent run `~/bin/lh-dev-switch fix/qa-20261218-evan`
  (rebuild API when `rust/` changed; dev console reloads for UI-only
  changes), then verifies the console URLs and `/api/health`.
- After each ticket/batch is live on gmktec, the orchestrator sends the
  product owner a browser-use test prompt with the branch, commit, URL
  `http://gmktec-lakehouse-dev.tail8220b5.ts.net:3010` (or `:3002` for the
  built console) and the account from `/home/gmktec/rantai/DEV-ACCESS.txt`.
- The full workspace verification block and a PR are done once the batch
  is green and tested; no direct push to `main`.

## Out of scope

- The 27 tickets outside "Fitur Evan (9)" in
  `/home/shiro/rantai/review/tickets-evan-20261218.md` (Tharreq's 12 and
  the 15 formerly unassigned); they start after this batch.
- Revamping any screen; changes stay inside the named fixes.
- Changing the signed-embed read model away from `Dashboard Viewer`
  (BI-26 D10 stays; `SEC-111` enforces coverage at publication instead).

## Handoff and review

### Track `fix/qa-evan-web-27-bld-34-35` (merged first, commits `3f08948de`..`958ee0470`)

Developer handoff, 2026-12-18:
- `3f08948de` WEB-27: narrow pipeline editor (rail stacks until desktop,
  filter condition row stacks until desktop, min-w-0/truncation, wrapped
  headers/tabs).
- `526086bd0` BLD-33 console label: Flow/Settings show Full rebuild with
  no incremental cursor for `kind === "batch"` even with a stale stored
  cursor.
- `dc0ab2b52` BLD-34 console: displayed refusals use 1-based `Input N` /
  `Step N` while wire `inputs[i]`/`steps[i]` targeting stays; stale save
  refusal clears when the definition changes; columns state is honest
  (`none`/`loading`/`unavailable`/`ready`) and fields stay free text;
  left-join help says NULL; `/pipelines/new` HTTP-redirects to
  `/pipelines/create`.
- `958ee0470` BLD-35: classify `not published:` reasons (raw and
  `Failure(description="…")` wrapped), scan past >6 upstream errors, keep
  upstream `failed during` out of the banner, keep fallback.
- Developer checks: `bun test src/features/pipelines src/lib/pipeline-editor.test.ts src/lib/pipeline-text.test.ts src/components/app-shell/nav-config.test.ts` -> 434 pass, 0 fail (19 files); eslint on touched files clean; `git diff --check HEAD` clean. `bun run typecheck` had pre-existing missing `@tiptap/*` typings in untouched `src/features/dashboards` files; no errors in touched files. Browser check at 768/320 not run by developer.

Review (orchestrator), after merging into `fix/qa-20261218-evan`:
- Re-ran the same bun test set on the merged tree: 434 pass, 0 fail (54.34s); eslint on all touched files clean.
- Diff checked against the decisions: no Rust/dashboards/copilot/upload files touched; `displayErrorMessage` keeps the wire path for `errorTarget`; `saveStale` only clears display, not targeting; start of `cargo`/synthetic errors unchanged.
- Findings: none blocking. Note for QA: `/pipelines/new` redirect is config-level, verify on the dev server (already asked the gmktec agent to curl it).
- Not yet tested by owner; track 1 deployed to gmktec branch `fix/qa-20261218-evan` at `958ee0470` and test prompt sent.

### Track `fix/qa-evan-bld-33-34-36` (API, commit range `271ba4049`..`a776b3454`)

Developer handoff, 2026-12-18 (all three tickets in the first commit because
they overlap the same pipeline API files):
- BLD-33: target zone closed to `silver`/`serving`; `bronze` keeps its fixed refusal; unknown target zones get `TARGET_ZONE_REFUSED` naming the allowed choices. Input zones closed to `bronze`/`silver`/`serving`, legacy `gold` canonicalised to `serving` at create/update/generate/restore/assistant paths; compiler enforces the same closed set. Route/unit tests for gold normalisation and unknown zones.
- BLD-36: draft prompt matches `parse_transform` grammar; model-proposed `sourceTable` sanitised like `targetTable`; `generate` and `draft -> ready` strict `DESCRIBE` probe refuses unknown tables/columns before storing/promoting; realistic model-response and invalid-column/table tests.
- BLD-34 API: `READS_NOT_INPUT` names the declared input when SQL reads its underlying table (`this step reads orders_raw; read it by its input name orders`), preserving `steps[i]`; pipeline save/preview hidden-table refusal uses `inputs[i]: you may not read this table; ask an administrator for read access` while other surfaces keep SEC-20/GOV-7 wording; first `Run now` fixed 409 no longer exposes `PIPELINE_RUN_TOKEN` (operator detail stays in log); tests updated.
- Verification: `cargo fmt --check`; `cargo clippy -p lakehouse-api --all-targets -- -D warnings`; unit `pipeline_compile::tests` 70 passed, `create_route::` 5, `generate_route::` 10 plus targeted lib tests; integration `pipeline_definition_save::` 36 passed, `pipeline_preview::` 14, `sec11_guard::` 4. Not verified: full workspace suite / full `it` binary.

Review: merged after A1/R2; overlapping `routes/ai/tools/pipelines.rs` auto-merged (R1 adds a gold-target assistant create test; A1 r2 changes only the tool body/test). No findings yet; compiler/test verification after merge is the gmktec API build and retest.

### Track `fix/qa-evan-bld-37` (commit `0ec6f88e8`)

Developer handoff, 2026-12-18:
- Upload Review gets default-ON `runDownstream`; `POST /api/uploads/{id}/ingest` validates boolean and stamps `lakehouse/run-downstream` run tag; dependency and chain sensors filter root runs by it (`false` starts no downstream pipeline; absent/`true` keeps cascade); per-pipeline re-upload switch unchanged.
- `GET /api/pipelines/{id}/reupload-chain`: `ChainStepView.recorded_at` serialises RFC 3339 (DATA-78); chain sensor recognizes a downstream targetLag pipeline launched by `authored_lag_sensor` as this re-upload's run and records `started` without duplicate tagged launch.
- Setting/changing target lag seeds `pipeline_lag_state` baseline to current input tokens (met, no run); a later real change runs; applied in `apply_set_target_lag` and create with target lag.
- Verification: `cargo check -p lakehouse-api -p lakehouse-store`; store `pipeline_chain::` 8 passed; API `pipeline_reupload_chain::` 13 passed; Dagster `test_reupload_chain.py` 39 passed + `test_authored_factory.py` passed in combined run (182 passed, 1 new-test expectation fixed and rerun); `bun test src/features/connectors/upload-file-page.test.tsx` 105 passed; `bun run typecheck`; scoped lint; Python lints. Not verified: `cargo test -p lakehouse-api --lib pipeline_lag::` and new `upload_routes` integration tests timed out before finishing; full Dagster/bun suites timed out.

Review: merged cleanly (auto-merge in `authored_pipelines.rs`/`pipelines.rs`); verify `pipeline_lag` + `upload_routes` tests on CI/next run; gmktec API/Dagster rebuild will compile.

### Track `fix/qa-evan-ai-49-50` round 2 (commits `3cf16c50e`, `340f65c68`)

Developer handoff, 2026-12-18, after owner QA found two open items:
- AI-49: expanded `is_internal_reasoning` markers for paraphrased permission-note reasoning (first sentence, technical name, permission notes, etc.); strengthened prompt rule to forbid quoting/paraphrasing/discussing internal rules/permission notes and apply them silently; added exact QA phrases as tests; prompt pins/ceilings updated.
- AI-50: `set_pipeline_target_lag` treats object targetLag with missing/null/empty-string `kind` as clear (None) while omitted targetLag and invalid non-empty kinds remain refused; `target_lag_summary` says “Clears the target lag…” for null or unknown-kind object; `tool-step.tsx` shows cleared for `{}`/null result; added Rust DB-backed test and TS test; tool schema/fixture unchanged.
- Verification: `cargo fmt --check`; clippy `lakehouse-api --all-targets`; `routes::ai::` lib 748 passed (2 ignored); gate 44, prompt 92, set_pipeline_target_lag 6; `ai_chat_stream::` 4, `ai_sql_help` 1, `ai_prompt_size` 1; `bun run typecheck`; targeted bun tests 87 passed; eslint clean.

Review: fast-forwarded onto integration; no conflicts. Orchestrator verified `bun test` merged TS suite (891 passed across 63 files) and `cargo fmt --check`; full Rust build verified via gmktec deploy.

### Track `fix/qa-evan-sec-111` (commit `fd934b421`)

Developer handoff, 2026-12-18:
- Embed publication: `PUT /api/dashboard/boards` applies SEC-90 publisher-coverage guard to `embedOrigins` edits on an already-enabled board (unless same request disables embedding), not only `embed: true`; Share dialog hides allowed-sites editor when coverage refusal is shown. Sample-token/assistant paths already covered by SEC-90 tests.
- Narrow-role editing: dashboard page trusts only loaded board's `access.level`, resets edit mode when below edit, gates edit controls by `canWrite` rather than global `dashboard:write`; server remains authoritative.
- Tests: Rust `embed_publisher_coverage::` 8 passed, `dashboard_access_routes::` 39 passed; TS dashboard tests 51 passed; typecheck; scoped eslint. Not verified: clippy interrupted, full suites/staging live `EMBED_SECRET` not run.

Review: merged cleanly; no findings yet.

### Integration status after all tracks merged (local `d2a086e14`)

Merged tree checks run by orchestrator before deploy: `bun test` scoped to pipelines/copilot/auth/app-shell/upload/dashboard files -> 891 passed, 0 failed (63 files); `cargo fmt --check` pass; Python lint guards pass. `bun run typecheck` still has pre-existing missing `@tiptap/*` typings in untouched dashboard report-editor files. Forced Rust/Python compile+test verification happens on gmktec deploy/CI.

New product finding from QA (not in this batch): an SSO JIT user with no stored `app_user_role`/`app_user_tenant` loses mapped roles/tenant when `pipeline_actor` reloads the author from Postgres, so pipeline save is refused with another tenant's catalog message. Dev stack fixed by adding tenant membership for QA SSO users; a backlog item is needed.

### QA retest round 2: BLD-37 step 5 duplicate lag run

Commits pushed to `fix/qa-20261218-evan`: `53f2dd907` (fix) and `b8b885446` (clippy allow).

- Failure found by QA step 5: after an ON re-upload launched Gold through `Sensor · chain` (run `827947e2`), Gold's lag state never recorded those input tokens as consumed. Five minutes after Silver changed, `Sensor · lag` launched a duplicate Gold run (`a954ddd9`) even though the switch-OFF upload at 00:17 started no new Silver run.
- Fix: `pipeline_lag::consume_reupload_chain_run` checks the pipeline's recent runs and, when a `SUCCESS` run tagged `lakehouse/reupload-root` finished after the change was first seen (`pending_since`) or after the previous check (`last_check_at`), consumes the current tokens once (`consumed_at = endTime`). An older chain run cannot consume a later change.
- Test fix: `a_real_input_change_after_the_seeded_baseline_requests_a_run` now checks the first tick inside the target lag (Wait, `pending_since` recorded) and the later tick when the lag budget is reached (Run). The prior single 30-second tick was wrong because an input without a commit time starts its lag clock at the first check that sees the change.
- Verification (local): `cargo fmt --check`; `cargo clippy -p lakehouse-api --all-targets -- -D warnings`; `cargo test -p lakehouse-api --lib pipeline_lag:: -- --test-threads=4` -> 58 passed, 0 failed (4300 filtered out), 37.69s. The SEC-111 coverage integration test needed an explicit `too_many_lines` allow under clippy (`b8b885446`).
- Not verified locally: full workspace tests, `cargo test -p lakehouse-api` integration target, Dagster tests, staging acceptance.
- Deployed to gmktec at `b8b885446`: API healthy (`{"status":"ok","database":"ok","version":"0.2.1"}`), `GIT_SHA=b8b885446...`; Dagster unchanged at `9d019926c` (API/code-location op-source mismatch warning remains, unrelated to this Rust-only fix).
- Read-only pre-retest state: Gold `consumed_tokens = fp:3:9058356303631715677:7398954279216943088`, `consumed_at = 2026-12-18 17:19:09+00`, `pending_since = NULL`, `last_status = met`, `last_check_at = 2026-12-18 18:47:39+00`; two Gold runs exist: `827947e2` (chain, tags `lakehouse/reupload-root`, `reupload-table=qa_bld37_source`) and `a954ddd9` (lag, duplicate). Fixture `/home/shiro/rantai/review/qa-bld37-source-step5.csv` (4 rows, new `4,300` row) prepared to force a real Silver token change during retest.
- Retest 2026-12-19 on gmktec (browser-use agent, NOT staging): **PASS**. ON upload of the 4-row fixture to `qa_bld37_source` (Replace its rows, switch ON) loaded at 02:25:59 UTC and triggered Silver run `2d20d580-e969-4726-b7f1-dab943a6bdf5` and Gold run `7387042e-358f-4a07-8574-a92fdee492d8` via `Sensor · chain`, 4 rows each; both Silver and Gold ClickHouse outputs include id=4/amount=300. After >8 minutes with no upload, Silver stayed at 3 runs (last `2d20d580`) and Gold stayed at 3 runs (last `7387042e`), Freshness Met, Current lag Up to date — no duplicate `Sensor · lag` run. Switch-OFF re-upload of the same file at 02:36:35 UTC produced no new Silver or Gold runs after ~3 minutes. Detail evidence names `bld37r_evidence/BLD-37_*` in QA case `LH-BLD-15-07`; Lark Task `BLD-37` note and QA case updated 2026-12-19. Still not merged / not staging acceptance; BLD-37 historical step 3 (break middle run) and full staging acceptance remain.

### QA close-out round: remaining Fail and PWF cases

Commits pushed to `fix/qa-20261218-evan`: `6615dc2b3` (pipelines) and `b388b768d` (WEB-26/command palette + Home). Deployed to gmktec at `b388b768d`; console rebuilt/recreated (`:3010` dev and `:3002` built console healthy); API remains `b8b885446`, Dagster `9d019926c`.

- `6615dc2b3`: `formatColumnType` folds `DateTime64(...)`/`DateTime(...)`/`Date32` into the shared schema labels (`DateTime`/`Date`) so input Columns and Preview agree (`LH-BLD-1-03`); `canonicalZone` shows legacy `gold.*` targets as `serving.*` in flow chart, editor initial output zone, stored/history pipeline text and pipeline list Target column (`LH-BLD-1-09`); pipeline detail loading/error banner no longer mentions `PIPELINE_RUN_TOKEN` (`LH-BLD-1-01`).
- `b388b768d`: Command Palette Recent pages are keyed `rantai-recent-pages:<user id>` and the legacy browser-wide key is removed (`WEB-26` / `LH-ADM-13-03` finding 1); Home sends no `/api/dashboard/fields` request without `dashboard:read` and omits the mart count (`WEB-26` / `LH-ADM-13-03` finding 2).
- Verification: `bun test` on the 8 touched test files -> 334 pass, 0 fail (1237 expects), 45.85s; ESLint on touched files -> 0 errors, 1 pre-existing exhaustive-deps warning in `pipeline-detail-page.tsx`; `bun run typecheck` still fails only in untouched `@tiptap/*` report-editor files and `report-chart-shelf` implicit any (no errors in touched files). No Rust changes in these two commits.
- gmktec fixtures prepared:
  - Role `QA BLD1 NoRead` (`1b00b663-cc31-4a54-95dc-53df628ff76d`) permissions `catalog:read, pipeline:read, pipeline:write`, scope `listed`, grants `silver.*` + `serving.*` only (bronze hidden); local user `qa-noread@lakehouse.test` / username `qa-noread` (`62a9677f-6ca1-412a-9627-6ae2a741ba51`), tenant Meridian Group, local auth verified login 200, `/api/catalog` hides `bronze.qa_bld37_source` and shows silver/serving.
  - Legacy fixture pipeline `pl-qa-bld1-legacy-gold` (`qa-bld1-legacy-gold`, ready, input `bronze.qa_bld37_source`, SQL step, target `gold.qa_bld1_legacy_out`, run_as Carol Admin) copied from `pl-qa-bld37-silver`; Dagster loaded `authored__pl_qa_bld1_legacy_gold` via reconciler reload; API detail still returns raw `gold` spelling, console normalizes display.
- API retests on gmktec:
  - `POST /api/pipelines` as `qa-noread` with readable silver input and hidden `bronze.qa_bld37_source` as input 2 -> `422 {"error":"inputs[1]: you may not read this table; ask an administrator for read access"}` (wire path remains, UI renders Input 2).
  - `LH-BLD-15-06` (BLD-36): `POST /api/pipelines/generate` valid instruction -> 201 draft `pl-qa-bld36-r2-valid-mxtuj9i4`; invalid unknown column -> 422 `steps[0]: This query names a column that does not exist. Reference: 2123a51fc7`; no invalid row stored. Lark `LH-BLD-15-06` updated Pass/Retested 2026-12-19 with gmktec evidence.
- Browser-use retests 2026-12-19 on gmktec (b388b768d; API b8b885446, NOT staging): all remaining 10 cases **PASS**.
  - BLD-34: `LH-BLD-1-01` (`/pipelines/new` -> `/pipelines/create`; `qa-bld1-01-retest` run `20bbe2d5` completed 2.8s, 4 rows, no `PIPELINE_RUN_TOKEN` in page text/loading); `LH-BLD-1-02` (left-join helper says NULL); `LH-BLD-1-03` (Columns and Preview both show `id Int64`, `amount Int64`, `_ingested_at DateTime`; preview 4 rows, no DateTime64); `LH-BLD-1-04` (DROP refusal shows "Step 1", stale error clears on edit, no pipeline created, source still 4 rows); `LH-BLD-1-05` (refusal "Step 1: this step reads qa_bld37_source; read it by its input name source"); `LH-BLD-1-06` (columns load for chosen table, old placeholder absent); `LH-BLD-1-08` as `qa-noread` (`/pipelines/new` redirect, Input 2 hidden table shows honest "Input 2: you may not read this table; ask an administrator for read access", no schema leak, no pipeline created).
  - BLD-33: `LH-BLD-1-09` (legacy `qa-bld1-legacy-gold` displays `serving.qa_bld1_legacy_out` in list/Flow/Text/Edit; run `c050e6e0` completed 2.8s, 4 rows; `serving.qa_bld1_legacy_out` count 4; no user-facing gold label); `LH-DATA-19-01` (fixed zone pickers; `qa-bld1-data19-retest` run `93d2f74d` completed 2.7s, 4 rows, no job-definition error; batch Flow/Settings show Full rebuild no cursor; lineage upload -> Bronze -> Silver -> Gold confirmed; chart not present).
  - `LH-ADM-13-03` (AI-49 + WEB-26): all 6 checks pass — Carol's Recent in scoped key `rantai-recent-pages:472bd9ae-...`, no unscoped key; Alice Home reload 19 requests, no `/api/dashboard/fields`, no 403, strip "Reads the tables you can see"; Alice Ctrl+K only Alice pages, no Carol entries; Build disabled for Alice with role title and read-only suggestions; returning Carol sees only her scoped recents.
  - Evidence dirs named in Lark QA cases: `bld34_evidence/`, `bld33_evidence/`, `adm13_evidence/`, and `bld37r_evidence/`; all 18 QA cases tied to the 9 Evan tickets now have a Pass or Pass with findings result and the 10 retested cases were updated to Pass/Retested 2026-12-19. Task notes for BLD-33, BLD-34, AI-49 and BLD-36 updated; task status remains In Progress until PR/merge.
- Still not done: full workspace verification, PR/merge to `main`, and staging acceptance. `LH-ADM-13-03` shares its two WEB-26 findings with the separate `WEB-26` task (not part of the 9-ticket batch; code fixed on this branch).
