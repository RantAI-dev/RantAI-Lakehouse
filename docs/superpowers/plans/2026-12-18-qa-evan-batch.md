# QA fixes 2026-12-18: Evan's nine tickets (Build, Copilot, Embed)

Base: `origin/main` at `91715b03a` (2026-12-18). Integration branch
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

Track 2 (`fix/qa-evan-bld-33-34-36`), Track 3 (`fix/qa-evan-bld-37`),
Track 4 (`fix/qa-evan-ai-49-50`) and Track 5 (`fix/qa-evan-sec-111`)
handoffs/reviews follow after their merge.
