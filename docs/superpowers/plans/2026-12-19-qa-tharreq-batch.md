# QA fixes 2026-12-18: Tharreq's twelve tickets (Dashboards, Alerts/Lineage, Copilot, Reports)

Base: `origin/main` at `31fcfbdfa` (2026-12-19). Merged as [PR #882](https://github.com/RantAI-dev/RantAI-Lakehouse/pull/882) on 2026-12-19 (merge commit `23c8852a2`) after full CI green (51 passed, 1 skipped, 0 failed; required `ci-required` success); all 20 QA cases Pass on gmktec; staging waived by product owner (gmktec acceptance). Integration branch
`fix/qa-tharreq-20261219`; this plan is its first commit. Each track below
works on its own branch off this commit; the orchestrator merges finished
tracks one at a time into the integration branch, deploys gmktec, sends
browser-use prompts, records Lark, runs full verification and opens the PR to
`main` once the batch is green.

Planner/reviewer: the orchestrating agent. Developer agents: separate
sessions, `opencode-go/deepseek-v4.1-flash` variant `high` (OpenCode via T3).
These are existing-screen bug fixes, not screen revamps, so the console-design
exception in `AGENTS.md` does not apply.

The twelve tickets are the "Fitur Tharreq (12)" table in
`/home/shiro/rantai/review/tickets-evan-20261218.md`; each row is in
`docs/core/BACKLOG.md` on this base. Read the feature page(s) named in each row
before editing.

| Ticket | Prio | Feature | Branch | Layer |
|---|---|---|---|---|
| `SEC-109` | P2 | `BI-19` (+`GOV-7`) | `fix/qa-tharreq-sec` | API + console |
| `SEC-110` | P2 | `BI-14` (+`BI-58`) | `fix/qa-tharreq-sec` | API |
| `BI-79` | P2 | `BI-16`, `BI-17` | `fix/qa-tharreq-charts` | BI + console |
| `BI-80` | P3 | `BI-17` | `fix/qa-tharreq-charts` | console |
| `BI-84` | P3 | `BI-2` | `fix/qa-tharreq-charts` | API + console |
| `BI-81` | P3 | `BI-26` | `fix/qa-tharreq-dashboard-ui` | console |
| `BI-85` | P3 | `BI-6` | `fix/qa-tharreq-dashboard-ui` | console |
| `DATA-84` | P3 | `BI-14` (+`BLD-15`) | `fix/qa-tharreq-dashboard-ui` | console |
| `AI-44` | P2 | `RPT-1` | `fix/qa-tharreq-ai` | API + console |
| `AI-45` | P3 | `BI-9` | `fix/qa-tharreq-ai` | API + console |
| `AI-47` | P3 | `BI-2` | `fix/qa-tharreq-ai` | API + console |
| `RPT-4` | P3 | `RPT-1` | `fix/qa-tharreq-rpt` | API + console |

Note: `SEC-108` (P1, Kafka internal broker address) is not part of this batch;
it stays in the remaining 15 tickets unless the owner pulls it forward.

## Decisions (planner)

### `SEC-109`: alert rules of other people

- `GET /api/alerts` (and the assistant `list_alert_rules`, which shares
  `listed_rules`) must return only rules the caller owns, rules the caller
  shares through a visible dashboard/chart where applicable, or all rules for
  a platform administrator (`*:*`). A narrowed user holding `alert:read` must
  not receive another person's mart, connector, pipeline or quality rules just
  because the underlying table is in reach. Keep the server authoritative:
  list, get/update/delete and the assistant tools use the same visibility
  helper.
- The `Rules & Digests` page and dashboard tile menu show only actions the
  caller can actually take: Edit configuration / Delete rule only for rules
  the caller may edit/delete; a `Dashboard Viewer` without `alert:read`/`alert:write`
  does not see an active "Alert me…" save flow (or sees a clear permission
  refusal without an active Save button). The backend still returns the same
  403/404 refusal without side effects.
- Keep target hiding (`targetHidden`) unchanged; never expose owner targets.
  Cover narrowed non-owner, owner, and `*:*` callers in Rust and console tests.

### `SEC-110`: forbidden table leak through lineage and preview

- `GET /api/governance/lineage?focus=<forbidden mart>` must behave like an
  unknown table: fixed `404` (`Asset not found` / the same body as a
  nonexistent focus), no dataset nodes, source agency, chart or dashboard
  names. Table access (`GOV-7` + tenant reach) is checked before reading
  lineage rows.
- `POST /api/dashboard/specs/preview` for a mart the caller may not read must
  return the same `404` regardless of whether the supplied column names exist;
  a wrong column name must not produce a 400 validation oracle before the
  table-access gate. Check the source/table gate before metric/column
  validation and preserve the existing 404 for unknown tables. Add a Rust test
  comparing forbidden/wrong-column, forbidden/real-column and unknown-mart
  answers.

### `BI-79`: the default 20-row limit must not silently lie

- A time-axis chart with no group-by keeps chronological order while applying
  the row cap; it must never order 20 dates by value and drop the actual
  earliest/next points silently.
- When a chart/group/map result is cut by the display limit, the API/UI marks
  truncation and the chart shows a plain sentence that rows were left out
  (fixed, localized copy; no raw query text). A World map with 21 countries
  must not say "20 groups" as if complete.
- Scatter cluster assignment and legend statistics are computed from the full
  result, not only the 20 displayed points; the cluster legend is readable
  (not clipped) and the plotted points remain bounded by the display limit.
- Add Rust/TS tests for chronological limit, truncation flag/copy, and
  full-result clustering with >20 points.

### `BI-80`: compact Rupiah and reference-line preview

- Compact IDR formatting uses Indonesian decimal punctuation (`Rp 3,01 M`,
  `Rp 1,20 M`) while keeping the configured decimal count; other locales keep
  their own separators. Add format tests.
- After changing the palette in Chart Builder, the reference line renders
  fully at the same value and label position as on the dashboard reader.
  Rebuild the preview option with the same reference-line layer/stacking as
  the reader; add a regression test or deterministic option assertion.

### `BI-84`: KPI comparing an incomplete month

- When the KPI's current period is incomplete (e.g. Nov 1–19), compare
  like-for-like day spans against the comparison periods (e.g. Oct 1–19 and
  Nov 1–19 last year) rather than comparing 19 days with full months, and mark
  the period as partial in the chart/preview label. If a comparison range
  cannot be formed, mark the period as partial instead of presenting a
  misleading percentage. Add query/label tests with the 1–19 November fixture
  shape from `LH-BI-2-03`.

### `BI-81`: embed sample token, narrow layout, auth/me noise

- In Share → Sample token, choosing "One chart" and a chart makes the sample
  token's `resource` be that chart (not the dashboard), matching the code
  sample; changing the chart/selection refreshes the sample. An expired sample
  token is marked expired and can be regenerated; Copy/Preview never presents
  a stale token as valid. The server still enforces chart scope.
- A signed embed at 390 px uses the mobile single-column tile grid like the
  console, instead of squeezing the desktop two-column grid; height
  postMessage still reflects the rendered content.
- The public/signed embed page must not call `GET /api/auth/me` (three 401s in
  the host console). Load embed data with the embed token alone through the
  public embed path; no authenticated /me probe.

### `BI-85`: unsaved dashboard filter lost when adding a chart

- Adding a chart in edit mode preserves the dashboard filter that was set but
  not yet saved: the chip and URL `?f=` state stay in sync and the new chart
  opens with the unsaved filter still applied. Add a console test for the
  edit-mode add-chart flow.

### `DATA-84`: Graph strip in flow order

- `/lineage?focus=` Graph strip orders nodes by data flow (upload → bronze →
  silver → gold → focus/chart), using the edge graph/topological order rather
  than sorting by kind name; it must agree with the Connections table. Keep
  cycles/focus-only nodes deterministic. Add a flow-order test with an upload
  feeding bronze → silver → gold.

### `AI-44`: Copilot report schedule validation and approvals link

- A report schedule request without an hour (`every Monday as a PDF`) must
  yield a valid schedule: ask for the hour, or apply the product's documented
  default hour and state it in the confirmation card; never produce
  `{kind:"weekly", weekday:1}` and then fail "That schedule is not valid."
- The assistant's answer and tool outputs name the real approvals page
  `/governance/approvals`, never `/agents/approvals` (404). Grep prompt, tool
  descriptions and console copy for the stale address.

### `AI-45`: subtitle follows grain change

- When `update_chart` (or the assistant's grain action) changes a chart's time
  grain from day to month, a default/auto subtitle such as "Total revenue per
  day" updates to the new grain (or is removed/derived from the saved grain).
  A custom user-written subtitle is not silently overwritten. Add an API/tool
  test and console assertion; verify on gmktec with the LLM.

### `AI-47`: state no metric before writing SQL

- For a numeric question where no saved metric matches, the assistant must say
  no saved metric exists before calling a SQL query/tool. Verify whether main
  already behaves this way after the earlier retest; if so, add the regression
  test/prompt pin and close the ticket with evidence rather than changing
  unrelated behavior. If it regresses, fix the prompt/tool decision order.

### `RPT-4`: report history and failed delivery state

- Subscription History shows the active recipient count (e.g. "1 recipient"),
  not `0 recipients`, and renders timestamps in the workspace's readable local
  time format, never raw UTC `2026-11-19 8:22:19.679267 +00:00:00`.
- Five consecutive real delivery failures increment `consecutiveFailures` and
  pause the subscription with the documented reason; a failure class excluded
  by `DEC-18` does not count. The subscription owner gets a console
  notification (and email when SMTP is configured) when a send fails; the
  failure is visible in alerts/notifications. Removing an unallowed outside
  recipient clears that error message.
- Test with real delivery failure paths and on gmktec Mailpit; do not treat an
  `emailSetUp=false` environment as proof of the failure counter.

## Verification and integration

- Each developer runs only checks for touched languages, in the foreground,
  with the shared cargo target cache and `CARGO_BUILD_JOBS=2`. Report exact
  commands and counts in the handoff; write *not verified* for anything not
  run (full workspace, integration binary, staging).
- Orchestrator merges tracks into `fix/qa-tharreq-20261219`, resolves
  conflicts hunk by hunk, reruns scoped checks, pushes, and deploys gmktec via
  the dev stack switch. All acceptance/retests are on gmktec; staging is
  waived by the product owner for this workflow.
- After each ticket/track is live, provide browser-use/API prompts with URL
  and credentials, then update Lark Tasks and QA Cases (including evidence
  paths). Finally run the full verification block, open a PR to `main`, merge
  only when CI is green, update `docs/core/BACKLOG.md` and Lark to Done.

## Track handoffs and review

### Dashboard UI track — `fix/qa-tharreq-dashboard-ui` (`BI-81`, `BI-85`, `DATA-84`)

**Developer handoff (child agent).** Commits `e874ca4cb` (BI-81), `aba40b28c`
(BI-85), `27fc0c1a9` (DATA-84).

Checks run:
- `bun test <19 touched/related test files>` — 155 pass, 0 fail, 512 expect calls.
- `bun --bun eslint <all changed files>` — passed.
- `bun run typecheck` — failed only on pre-existing missing `@tiptap/*`
  imports in untouched report-editor files (`report-editor-*`,
  `report-chart-shelf`); no errors in files touched by this branch.
- `git diff --check` — clean.
- Not verified: full Rust workspace (no Rust files touched), full
  `bun run test` / `bun run lint`, browser/gmktec/staging.

**Review (orchestrator).** Merged into `fix/qa-tharreq-20261219` at
`5ae3d8b5d`.
- [BLOCKER fixed] `35fd3bc80`: the token-only skip added to `AuthProvider`'s
  effect made it depend on `pathname`, so every normal console navigation
  re-probed `GET /api/auth/me`. The effect now depends only on
  `isTokenOnlyPath(pathname)`: `/embed`, `/public`, `/render` skip the probe
  and ordinary routes load once on entry. Re-ran `bun test` on the 9
  auth/dashboard/lineage test files — 81 pass, 0 fail, 281 expect calls;
  `bunx eslint` on all touched files — clean.
- [Observation, accepted] The Connections table keeps the API's raw edge row
  order while showing all three correct edges with the right direction/kind;
  the Graph strip is now in topological flow order. Ticket scope is the Graph
  strip; recorded in retest evidence.
- [Observation, accepted] In Chart Builder before saving, the new chart
  preview showed `12 groups` while the saved dashboard chart applied the
  unsaved `negara is Jepang` filter. The ticket's required chip/URL/saved-chart
  behavior passes; noted for follow-up.
- [Observation] gmktec deploy at `35fd3bc80`: API and console healthy on
  `:3010`/`:3002`; Dagster stays `9d019926c` (API/Dagster op-source mismatch
  warning remains).

**gmktec retest (2026-12-19 14:25–14:35 +07:00, Carol admin, browser-use;
staging waived by product owner).** Evidence:
`C:\Users\kleop\lake-test\tharreq_evidence\` (16 files).
- `LH-BI-26-01` (BI-81) **PASS**: Signed embedding enabled; Dashboard sample
  token payload `resource: {"dashboard":"b_f9ce2093"}`; switching to One chart
  and `u_b04f72a4` produced `resource: {"chart":"u_b04f72a4"}`, exp−iat=3600.
  Advancing `Date.now` by +2h showed `SAMPLE TOKEN (EXPIRED)`,
  `aria-invalid="true"`, Copy disabled, Preview removed, expired message;
  Regenerate restored a valid token.
- `LH-BI-26-02` (BI-81) **PASS**: 390×844 viewport, no horizontal overflow,
  single-column tile stack (x=17 y=50 w=356 h=749); reload network capture 78
  requests, 0 `/api/auth/me`, 0 401s; embed data/frame calls 200.
  Evidence `LH-BI-26-02_embed_390px.png`, `LH-BI-26-02_embed_network.txt`.
- `LH-BI-6-25` (BI-85) **PASS**: unsaved filter `negara is Jepang` chip and
  `?f=` URL preserved into Add chart, after Cancel/Back and after saving a new
  chart; both charts rendered filtered (builder preview observation above).
  Test chart deleted and filter reset.
- `LH-BI-14-02` + `LH-BLD-15-08` (DATA-84) **PASS with Connections note**:
  Graph strip ordered upload `qa-bld37-source.csv` → Bronze → Silver → FOCUS
  `serving.qa_bld37_gold`; Graph box includes both pipelines; Connections
  lists all 3 edges correctly (row order observation above); no downstream
  chart exists. Evidence `LH-BLD-15-08_*.png`.

### Reports track — `fix/qa-tharreq-rpt` (`RPT-4`)

**Developer handoff (child agent).** Commit `eb5bb19e3` (RPT-4).
Changes: history falls back to the active recipient count for a delivery
recorded with 0 and formats timestamps with `formatDateTime`; delivery API
timestamps are RFC 3339 and `parseTimestamp` also reads legacy Rust
`OffsetDateTime` strings; changing/removing recipient chips resets the stale
unallowed-domain refusal; store query `latest_failed_for_owner` feeds
`reportFailures` in `GET /api/notifications` and the owner's console bell
(visible boards only, fail-closed); added a real `MailServerUnreachable`
scheduled-failure route test (5 failures increment `consecutiveFailures`,
pause with `PAUSED_AFTER_FAILURES`, notify owner only; DEC-18
`EMAIL_NOT_SET_UP` path stays uncounted/non-pausing).

Checks run:
- `cargo fmt --check` — clean.
- `cargo test -p lakehouse-store --test it report_subscriptions` — 16 passed.
- `cargo test -p lakehouse-api --lib routes::reports::tests` — 8 passed.
- `cargo test -p lakehouse-api --test it report_routes::` — 18 passed.
- `it ... route_auth::alerts::notifications` — 1 passed; `it ...
  dashboard_comments_routes::` — 16 passed.
- `bun test` on touched TS files — 66 passed, 0 failed; `notifications.test.ts`
  — 5 passed.
- `bun --bun eslint` on touched TS/TSX files — clean.
- Not verified by developer: `cargo clippy` (shared target contention),
  full `typecheck` (pre-existing `@tiptap/*` errors), browser/SMTP on gmktec;
  orchestrator re-runs Rust checks/full block and gmktec retest.

**Review (orchestrator).** Merged into `fix/qa-tharreq-20261219` at
`5f6c3ba59`; review fix `5fb306881` updates the stale `report_runner.rs`
comments that claimed the console has no per-user failure notice (the bell now
lists `reportFailures`; email still goes to the owner for scheduled failures).
Re-ran touched TS tests — 71 pass, 0 fail, 235 expect calls across 6 files;
`bunx eslint` on all touched TS files — clean; `cargo fmt --all -- --check` —
clean; `git diff --check` — clean. Rust scoped tests/clippy for this track are
part of the final verification block before the PR.
- [Observation, accepted] `latest_failed_for_owner` includes manual "Send now"
  failures in the bell; QA F2 reported no console warning after manual and
  scheduled failures, and manual failures remain uncounted/not emailed as
  before (`RPT-1` R9).

**gmktec retest Phase 1 (2026-12-19 16:05–16:10 WIB, Carol admin, browser-use;
gmktec dev stack at `944bfe16d`, staging waived by owner) — PASS.** Evidence:
`C:\Users\kleop\lake-test\tharreq_evidence\LH-RPT-1-06_*` (11 files including
`LH-RPT-1-06_network_evidence.txt`).
- Created subscription `bae15aad-e608-4988-b03f-6c3554eb9950` on
  `b_f9ce2093`: every day 10:00 `Asia/Jakarta`, PDF A4 portrait, one active
  recipient `Alice Analyst`. `emailSetUp:true` and `pdfSupported:true`.
- `Send now` failed immediately (09:07:07Z) with reason `The person who set
  this report up can no longer view or download dashboards.` (origin manual,
  `recipientCount:0`). **Caveat flagged:** failure was the owner-eligibility
  guard, not the expected Gotenberg/PDF-failure sentence, so the PDF-specific
  failure path was not reached; Gotenberg was untouched. This is a real,
  countable failure class (not `EMAIL_NOT_SET_UP`/`PDF_BUSY`) and is the
  pre-existing owner-role/SSO path, unrelated to the `RPT-4` code changes;
  phase 2 verifies the scheduled-failure counter/pause/email path.
- History displayed `Failed (send now) · Dec 19, 2026, 16:07 · 1 recipient`
  (local readable time, not raw UTC; 1 recipient, not 0); delivery API
  timestamps were RFC 3339 (`2026-12-19T09:07:07.166661Z` /
  `...07.167651Z`). `/api/notifications` returned the matching
  `reportFailures` item (`title:"A scheduled report could not be sent"`,
  reason, `at`, `board:"b_f9ce2093"`), and the bell dropdown showed it with
  `1m ago` and link to `/dashboards/b_f9ce2093`.
- Outside-domain refusal: adding `x@nowhere.example` produced the 400 sentence
  `An outside address is on a domain an administrator has not allowed for
  reports.`; removing the chip cleared both chip and red alert immediately;
  the unsaved form was discarded and the existing subscription remained.
**gmktec retest Phase 2 (2026-12-19 16:41–16:45 WIB, Carol admin, browser-use;
gmktec dev stack at `d4168fb50`, staging waived by owner) — PASS after one UI
fix.** Evidence: `LH-RPT-1-06_phase2_*` (8 files including network evidence).
- Ops ran 5 real scheduled failures through the API runner ticks on
  subscription `bae15aad-e608-4988-b03f-6c3554eb9950` (deliveries at
  09:34:19Z, 09:35:20Z, 09:36:19Z, 09:37:19Z, 09:38:20Z; all `origin=schedule`,
  status failed, `recipientCount=0`; reason unchanged owner-guard sentence).
  `consecutiveFailures` rose 1→5, pause only at 5; existing manual delivery did
  not count.
- Subscription API after run 5: `paused:true`, `consecutiveFailures:5`,
  `pausedReason:"Paused after 5 failed sends in a row. Fix the cause, then
  resume it."`, `lastDelivery` latest schedule failed id
  `6586d8cc-5d36-4dc0-8be7-09f2893ce948` (`startedAt 2026-12-19T09:38:20.189345Z`,
  `finishedAt ...09:38:20.191285Z`). History showed 6 failed rows (5 schedule +
  1 manual `(send now)`), newest first, each with readable WIB local time,
  `1 recipient`, and the plain reason; deliveries API timestamps all RFC 3339.
- Console bell: `/api/notifications` `reportFailures` had 1 item matching the
  latest delivery (subscription id, board `b_f9ce2093`, title, reason,
  `at 2026-12-19T09:38:20.189345Z`); dropdown showed it with relative time and
  link to `/dashboards/b_f9ce2093`.
- Mailpit: 5 emails with subject `A scheduled report could not be sent` to
  `carol@staging.rantai.invalid` (Bcc) at 09:34–09:38Z, plain reason in each;
  the 5th includes `Paused after 5 failed sends in a row. Fix the cause, then
  resume it.` and the 1st does not.
- **Initial Phase 2 FAIL (single UI gap)**: the subscription card showed only
  `Paused. <pausedReason>` and did not render the latest failed reason. Review
  fix `f71e767f1` updates `describeStatus` to append
  `Last failed send: <lastDelivery.reason>` when paused and the latest delivery
  is failed with a reason (leaving the DEC-18 `notSent` paused line unchanged);
  added unit and dialog tests. Re-ran
  `bun test src/features/dashboards/report-words.test.ts src/features/dashboards/subscriptions-dialog.test.tsx`
  — 39 pass, 0 fail, 138 expect calls; eslint clean; `git diff --check` clean.
  Deployed to gmktec at `f71e767f1` (console rebuilt; paused subscription and
  fixtures left intact; API/Dagster commit mismatch warning reappeared because
  test-only Rust changes rebuilt the API against Dagster `d4168fb50`).
- **Card recheck (2026-12-19 17:32 WIB, Carol admin) — PASS**: exact card text
  `Paused. Paused after 5 failed sends in a row. Fix the cause, then resume it.
  Last failed send: The person who set this report up can no longer view or
  download dashboards.`; DOM `innerText` contains both required sentences; API
  unchanged (`paused:true`, `consecutiveFailures:5`, same last delivery);
  subscription left paused/intact. Evidence:
  `LH-RPT-1-06_phase2_card_fixed.png`.

### AI track — `fix/qa-tharreq-ai` (`AI-44`, `AI-45`, `AI-47`)

**Developer handoff (child agent).** Commits `d7fbfdba2` (AI-44),
`3fb5b318f` (AI-45), `30a96e3c3` (AI-47).
Changes: assistant report schedule calls fill product defaults (weekly
Monday 08:00, minute 0, monthly day 1) and the Confirm card states the saved
time/zone; Build prompt approval links point at `/governance/approvals` and
`tool_schemas.json` is regenerated for the schedule description; `update_chart`
rewrites an auto subtitle `<title> per <old grain>` when the grain changes
while preserving custom subtitles; the shared named-metrics prompt rule and
empty `list_metrics` result note require saying no saved metric matches before
`run_sql`, with prompt hash/size pins updated.

Checks run:
- `cargo fmt --all -- --check` — pass.
- `cargo clippy -p lakehouse-api --all-targets -- -D warnings` — pass
  (isolated target `/tmp/opencode/qa-tharreq-ai-target`, shared cache left
  untouched).
- `cargo test -p lakehouse-api --lib routes::ai::` — 756 passed, 0 failed,
  2 ignored.
- Integration filters via `--test it`: `ai_ask_back_turn::a_metric_lookup_with_no_match_tells_the_model_to_say_so_before_sql`
  — 1 passed; `ai_report_tools::a_report_schedule_without_an_hour_uses_the_product_default_and_the_card_states_it`
  — 1 passed; `ai_prompt_size::the_chat_prompt_and_its_tools_stay_under_the_owner_target`
  — 1 passed; `ai_sql_help::a_chat_with_no_allowlist_is_offered_today_s_tools_and_today_s_prompt`
  — 1 passed.
- `bun test` on touched copilot tests — 50 passed, 0 failed, 141 assertions;
  eslint on those files — pass.
- `bun run typecheck` — failed only on pre-existing `@tiptap/*` errors in
  untouched files.
- Not verified by developer: full workspace/it suite, browser/LLM on gmktec;
  orchestrator runs final verification block and gmktec retest.

**Review (orchestrator).** Merged into `fix/qa-tharreq-20261219` at
`c3734e2da`; review fix `7b34f2f30` also points the overview activity feed's
approval href (`lakehouse-store/src/overview.rs`) at
`/governance/approvals` and updates the stale Dagster comment, with a unit
test pinning the activity href. Re-ran touched copilot tests — 50 pass, 0
fail, 141 expect calls; `bunx eslint` on those files — clean; `cargo fmt --all
-- --check` — clean; `git diff --check` — clean. Rust scoped tests/clippy are
part of the final verification block before the PR.
- [Observation] `AI-47` adds the no-match note and prompt pin; the live
  gmktec LLM retest (`LH-BI-2-07`) is still needed to prove the model obeys
  the order.
- [Observation] `AI-44` retest on gmktec is still needed for the actual
  Copilot request (`LH-RPT-1-08`/`LH-RPT-1-09`), including the Approvals
  answer link; `AI-45` needs the live "Make this monthly" request
  (`LH-BI-9-09`).

**gmktec retest 2026-12-19 17:49–17:58 WIB (Carol admin, browser-use on
`f71e767f1`; staging waived by owner).** Evidence in
`~/rantai/RantAI-Lakehouse/test-evidence/` per case.
- `LH-RPT-1-08` (AI-44) **PASS**: Copilot Build "Send this dashboard to me
  every Monday as a PDF." returned a `create_report_subscription`
  needs-confirmation card with summary `every Monday at 08:00 (the report time
  zone)`, no "That schedule is not valid."; Confirm executed and created
  subscription `4ff73b4f-c75a-4340-9ef0-6dc006a0ad41` — weekly Monday 08:00
  `Asia/Jakarta`, PDF A4 portrait, recipient Carol alone, `paused:false`.
  Existing paused RPT subscription untouched.
- `LH-RPT-1-09` (AI-44) **PASS**: Build "Send this dashboard every Monday at
  09:00 as a PDF to Alice Analyst." called `find_report_recipients` then
  `create_report_subscription` -> pending approval `appr-374157fc-e4af-4036-a6fe-f4cf837a5d57`
  (`run-appr-1e916baf-997a-493c-9409-8e0138f92033`), no subscription executed.
  Answer says waiting in Approvals (`/governance/approvals`); card link
  `/governance/approvals?id=appr-...`; page 200 shows the pending row; no
  `/agents/approvals` in answer/DOM/network. Requester Carol's Approve/Reject
  disabled ("You asked for this action; someone else must approve it"), so
  rejection is not available to the requester; approval remains pending and
  the subscription list is still only the two existing items (no Alice/09:00
  subscription).
- `LH-BI-9-09` (AI-45) **PASS**: temporary chart `u_6dd22119` (source
  `qa_bi84_daily`, line, title `QA AI45 Total revenue`, subtitle
  `QA AI45 Total revenue per day`, X `tanggal`, grain day) updated via
  Copilot Build "Make the QA AI45 Total revenue chart monthly." with
  `update_chart` grain month, `updated:true`; reloaded dashboard API and tile
  show subtitle `QA AI45 Total revenue per month` and no `per day`; temp chart
  deleted afterwards, board/other chart/paused subscription untouched.
- `LH-BI-2-07` (AI-47) **FAIL**: Ask "What is the average jumlah in
  mart_wisman?" streamed status/reasoning → `run_sql` directly (`toolTrace:
  [run_sql]` only), with no `list_metrics` call, no empty metric note, and no
  pre-SQL sentence saying no saved metric exists; final SQL answer was
  correct (11,569.68 across 720 rows) but decision 6's before-query statement
  was missing. Evidence `LH-BI-2-07_final_answer_tool_steps.png`,
  `LH-BI-2-07_ai_chat_events.txt`.

**Review fix for AI-47 (`5a105781b`).** Widened the shared
`named_metrics_first!` rule to ANY numeric/aggregate question (total, count,
average, percentage, share, growth, ranking) and explicitly requires
`list_metrics` even when the question names a table or column; strengthened
the empty `list_metrics` result note to say no saved metric exists before
`run_sql` and never after; added the same order to the `run_sql` tool
description; updated `tool_schemas.json`, prompt hash and size pins. Checks:
`ai_prompt_size::the_chat_prompt_and_its_tools_stay_under_the_owner_target` —
pass (admin Build 80,758, admin Ask 21,733, viewer Build 34,834);
`ai_sql_help::a_chat_with_no_allowlist_is_offered_today_s_tools_and_today_s_prompt`
— pass (new hash `b2f4c1a3...20b9`); `routes::ai::registry::tests` — 44 passed,
1 ignored (schema snapshot byte-identical); `routes::ai::prompt::tests` — 93
passed; `tool-step.test.tsx` — 32 passed; eslint/fmt/diff-check clean.
Deployed to gmktec at `5a105781b`; live AI-47 retest pending.

**AI-47 retest at `5a105781b` (2026-12-19 19:10–19:12 WIB, Carol admin, fresh
Ask chat, session `c_db66c022`) — FAIL on event order criterion 2.**
Evidence `LH-BI-2-07_ai47_fix_visible_timeline.png`,
`LH-BI-2-07_ai47_fix_ndjson_events.txt` (also synced to
`shiro@100.99.199.33:~/rantai/RantAI-Lakehouse/test-evidence/`).
- Criterion 1 PASS: `list_metrics` called twice before `run_sql` (with
  `mart_wisman` and no args), both returned `metrics:[]` + exact no-match note.
- Criterion 2 FAIL: no delta/visible assistant text before `run_sql`; the
  "No saved metric matches this..." sentence appears only after `run_sql` in
  delta/final answer, and the pre-SQL mention exists only in the internal
  reasoning event. Visible timeline: Thought → List metrics → List metrics →
  SQL query (`avg(jumlah)` from `serving.mart_wisman`) → final answer.
- Criterion 3 PASS: final answer 11,569.68 across 720 rows, total 8,330,172,
  explicitly says no saved metric matches.

**Review fix for AI-47 event order (`9e3bcd17b`).** The chat loop now tracks a
successful `list_metrics` result with empty metrics + no-match note; when the
model calls `run_sql` without having written a no-match sentence in visible
assistant content, the loop emits the fixed sentence
`No saved metric matches this question, so I will compute the figure directly
from the data.` as a `delta` event BEFORE the `tool run_sql` event, and
prepends it to the final answer if the model omitted it. Added streaming
regression test
`ai_ask_back_turn::a_run_sql_after_empty_metrics_says_no_saved_metric_before_the_query`
— pass (asserts list_metrics tool event < no-match delta < run_sql tool event,
and final answer names no-match fact); existing
`ai_ask_back_turn::a_metric_lookup_with_no_match_tells_the_model_to_say_so_before_sql`
— pass; `cargo fmt --all -- --check` — clean. Deployed to gmktec at
`9e3bcd17b`.

**AI-47 final retest (2026-12-19 20:45–20:47 WIB, Carol admin, Ask fresh chat,
session `c_a1bfaa25`, commit `9e3bcd17b`) — PASS.** Evidence:
`C:\Users\kleop\lake-test\tharreq_evidence\LH-BI-2-07_ai47_order_fix_visible_timeline.png`,
`LH-BI-2-07_ai47_order_fix_ndjson_events.txt` (also synced to
`shiro@100.99.199.33:~/rantai/RantAI-Lakehouse/test-evidence/`, 93 files
14,176,471 bytes matching local).
- Criterion 1 PASS: `list_metrics` at NDJSON event index 3 (args
  `{"mart":"mart_wisman"}`) before `run_sql` at index 12; result
  `metrics:[]` + exact no-match note.
- Criterion 2 PASS: delta events 5–11 (before `tool run_sql` index 12)
  concatenate to `No saved metric matches this question, so I'll compute it
  from the mart.` (model wording may vary; transient preamble not shown as its
  own visible bubble, NDJSON order proves it precedes the query).
- Criterion 3 PASS: SQL `SELECT round(avg(jumlah), 2) AS rata_rata_jumlah FROM
  serving.mart_wisman` returned `11569.68`; final answer states `11,569.68`
  across 720 rows and `No saved metric matches this question, so the figure
  was computed directly from the table.` (observation: final answer omitted
  the total `8,330,172` because the SQL selected only the average; not a
  failure of the case).
- All 12 Tharreq tickets / 20 QA cases are now PASS on the gmktec dev stack.

### Security track — `fix/qa-tharreq-sec` (`SEC-109`, `SEC-110`)

**Developer handoff (child agent).** Commits `00e7db3dd` (SEC-109),
`9b754cbd2` (SEC-110).
Changes: `AlertScope::can_see_rule` now applies ownership/sharing
(owner, chart alerts on visible charts, digests on visible dashboards, every
rule for `*:*`) on top of `SEC-91` data reach; incident visibility keeps the
wider data-reach helper; REST list and assistant `list_alert_rules` share
`visible_rules`; console rules list/page gates edit/toggle/delete by
`may_manageRule` and hides `Alert me…` from callers without alert read/write.
`SEC-110`: lineage table-shaped focus is checked for `GOV-7` table access and
tenant reach before reading lineage rows and answers fixed `404 Asset not
found`; `POST /api/dashboard/specs/preview` checks all preview marts/source
visibility before metric/column validation and returns the same fixed 404 for
forbidden and unknown marts.

Checks run:
- `cargo fmt --all -- --check` — pass.
- `cargo clippy -p lakehouse-api --lib --tests -- -D warnings` — pass.
- `cargo test -p lakehouse-api --lib alert_scope::tests` — 5 passed; `--lib
  hidden_targets` — 4 passed.
- Integration binary on final tree: `alert_scope_sec91` — 8 passed;
  `chart_lineage_routes` — 6 passed; `dashboard_access_routes::a_forbidden_mart_preview...`
  — 1 passed; `maps_routes::a_region_chart_on_an_uploaded_map...` — 1 passed.
- Earlier full module runs on the same branch: `alert_targets_hidden` 11,
  `chart_alerts` 23, `dashboard_access_routes` 40, `ai_lineage_chart_tool` 7,
  `route_auth::alerts` 8, `alert_test_route` 8, `lakehouse_tenant_scope` 87,
  `digest_and_alert_read_as` 10.
- `bun test` touched console tests — 77 pass, 0 fail, 242 expect calls;
  `bun --bun eslint` touched console files — 0 errors, 1 pre-existing warning at
  `src/features/alerts/alerts-page.tsx:117`.
- `bun run typecheck` — failed only on pre-existing `@tiptap/*` errors.
- Not verified by developer: full workspace Rust, full console suite,
  compose, gmktec; orchestrator runs final verification block and retest.

**Review (orchestrator).** Merged into `fix/qa-tharreq-20261219` at
`1e088183a`. Re-ran touched console tests (`alerts-page.test.tsx`,
`alert-rule-page.test.tsx`, `dashboard-page-role.test.tsx`) — 74 pass, 0 fail,
231 expect calls; `bunx eslint` on all touched TS files — 0 errors (same
pre-existing warning); `cargo fmt --all -- --check` — clean; `git diff
--check` — clean. Rust scoped tests/clippy are part of the final verification
block before the PR.
- [Observation] `preview_marts_visible` covers drill previews too; existing
  `dashboard_access_routes` drill tests pass (the preview still runs as the
  resolved viewer and the tenant statement gate).
- Retest on gmktec: `LH-EXTRA-12`, `LH-GOV-7-03`, `LH-BI-19-05` (SEC-109) and
  `LH-BI-14-03`, `LH-BI-58-05` (SEC-110) still need the narrowed-role browser
  retest after deploy.

**gmktec retest 2026-12-19 18:07–18:14 WIB (qa-sec / qa-sec-viewer / Carol
admin, browser-use on `f71e767f1`; staging waived by owner) — all five PASS.**
Fixtures: `qa-sec` role `QA SEC Narrow` (dashboard/catalog/lineage/alert read;
only `serving.mart_wisman`), `qa-sec-viewer` Dashboard Viewer (`dashboard:read`
only), Carol rule `al_16c917ae` on `mart_wisman` target
`https://hooks.example.test/sec109`; created qa-sec own chart alert
`al_60d0f960` (chart `u_b04f72a4`, email `qa-sec@lakehouse.test`) and left in
place; paused RPT subscription untouched; ended signed back in as Carol SSO.
Evidence: `C:\Users\kleop\lake-test\tharreq_evidence\` per case screenshots.
- `LH-EXTRA-12` **PASS**: qa-sec `/api/auth/me` role `QA SEC Narrow` with only
  dashboard/catalog/lineage/alert read; `GET /api/alerts` → 200 `{"rules":[]}`
  (Carol rule `al_16c917ae`, owner `472bd9ae-...`, target
  `https://hooks.example.test/sec109` absent); `/alerts?tab=rules` shows
  `No results.` with no edit/delete/toggle/clickable Carol rule; PUT/DELETE
  `al_16c917ae` as read-only qa-sec → 403
  `{"error":"permission_denied: alert:write"}` and no mutation (non-owner
  alert:write 404 covered by Rust tests). Evidence
  `LH-EXTRA-12_rules_empty_no_carol.png`.
- `LH-GOV-7-03` **PASS**: same narrowed-role alert surface; write attempts 403
  `permission_denied: alert:write`; no mutation; Carol rule unchanged.
  Evidence `LH-GOV-7-03_rules_empty_no_carol.png`.
- `LH-BI-19-05` **PASS**: qa-sec chart tile menu has `Alert me…` and
  `Where does this come from`; saved own-email chart alert via `POST /api/alerts`
  → 200 rule `al_60d0f960` (`QA SEC Narrow` owner, chart `u_b04f72a4`,
  condition any_rows, email target), visible success "Alert saved / It is sent
  once when the value crosses the line, and once when it is back."; later
  `GET /api/alerts` returns only own `al_60d0f960` with Carol rule/target still
  absent. qa-sec-viewer `/api/auth/me` permissions only `dashboard:read`; chart
  tile menu has no `Alert me…`; `GET /api/alerts` → 403
  `permission_denied: alert:read, alert:write`. Evidence
  `LH-BI-19-05_qasec_chart_menu_alert_me.png`,
  `LH-BI-19-05_qasec_alert_saved.png`,
  `LH-BI-19-05_qasec_rules_own_alert.png`,
  `LH-BI-19-05_viewer_chart_menu_no_alert.png`.
- `LH-BI-14-03` **PASS**: qa-sec `GET /api/governance/lineage?focus=serving.mart_kuliner`
  → 404 `{"error":"Asset not found"}` and `?focus=serving.mart_nope` → identical
  404; `?focus=serving.mart_wisman` → 200 supported:true with nodes
  `chart:u_b04f72a4`, `dataset:wisman-bulanan`, `source:Badan Pusat Statistik`,
  `table:serving.mart_wisman` (focus) and 3 edges. qa-sec-viewer
  `GET /api/governance/lineage?focus=serving.mart_wisman` → 403
  `permission_denied: lineage:read`; "Where does this come from" panel refusal
  "Lineage needs the lineage permission; ask your administrator." Evidence
  `LH-BI-14-03_qasec_lineage_forbidden.png`,
  `LH-BI-14-03_qasec_lineage_allowed_wisman.png`,
  `LH-BI-14-03_viewer_lineage_refusal.png`.
- `LH-BI-58-05` **PASS**: qa-sec `POST /api/dashboard/specs/preview` for
  `mart_kuliner` with wrong measure `no_such_column` and real measure
  `jumlah_usaha` both returned identical 404
  `{"error":"Gold mart 'mart_kuliner' not found in serving."}`; unknown
  `mart_nope` returned 404 `{"error":"Gold mart 'mart_nope' not found in
  serving."}` same shape; allowed `mart_wisman` dimension `negara` measure
  `jumlah` returned 200 with 12 rows (e.g. Malaysia 1571564, Singapura 1438784,
  Australia 1159316; truncated:false). Evidence
  `LH-BI-58-05_preview_refusals_evidence.png`.
- Carol control `GET /api/alerts`: includes unchanged `al_16c917ae` with target
  `https://hooks.example.test/sec109` and `al_60d0f960`; evidence
  `LH-GOV-7-03_carol_rules_both.png`, `LH-GOV-7-03_carol_dashboard_after.png`.

### Charts track — `fix/qa-tharreq-charts` (`BI-79`, `BI-80`, `BI-84`)

**Developer handoff (child agent).** Commits `6178fef46` (BI-79),
`f244bc92a` (BI-80), `ef4a1e664` (BI-84), plus clippy fixes `f0945fa55` and
`2b4c9b8e1`.
Changes: time-axis charts without a breakdown stay chronological and default
to date order; stored chart queries ask for one extra row past the display
limit and mark `truncated`/`truncatedLimit`, tiles show the fixed truncation
sentence and builder says "Showing the first N groups"; scatter/bubble clusters
read the full result into `clusterRows` while plotting the display limit, and
the cluster legend wraps/pages; compact IDR uses Indonesian decimal punctuation
with the configured decimal count; SQL-source preview carries reference lines
and replaced options redraw without entrance animation; KPI trend SQL returns
full + first-K-day span values/`__partial`/`__span_short`/`__span_days`, and
the console compares like-for-like spans, labels the period `· partial`, and
shows no misleading percentage when a comparison span is too short.

Checks run:
- `cargo fmt --check` — pass.
- `cargo clippy -p lakehouse-bi -p lakehouse-api --all-targets -- -D warnings`
  — pass.
- `cargo test -p lakehouse-bi --lib` — 687 passed, 0 failed, 4 ignored.
- `cargo test -p lakehouse-api --lib --no-run` + test binary:
  `chart_tile_limits` — 3 passed; `a_chart_preview_over_unsaved_sql_carries_its_reference_lines`
  — 1 passed.
- Bun touched suites (18 files) — 276 passed, 0 failed; `bun test src/lib` —
  1,633 passed, 1 skipped, 0 failed.
- `bunx eslint` touched TS/TSX — no findings; `tsc --noEmit` only pre-existing
  `@tiptap/*` errors in untouched files.
- Not verified by developer: full workspace Rust/integration tests, real
  ClickHouse SQL execution, gmktec browser retest.

**Review (orchestrator).** Merged into `fix/qa-tharreq-20261219` at
`e87e465b6` (auto-merged cleanly with SEC in `dashboard.rs`: `specs_preview`
keeps the SEC mart gate before params and uses `run_chart_spec_sql` for the
chart tile limit). Re-ran the touched chart/KPI/format test files — 134 pass,
0 fail, 930 expect calls across 10 files; `bunx eslint` on touched TS/TSX —
clean; `git diff --check` — clean. Full Rust workspace checks are part of the
final verification block before the PR.
- [Observation] BI-79 `LIMIT n+1` and BI-84 `LEFT JOIN`/`dateDiff` span SQL are
  pinned by Rust unit/wiremock tests; the real ClickHouse execution is verified
  in the gmktec retest (`LH-BI-16-03`, `LH-BI-17-02`, `LH-BI-17-03`,
  `LH-BI-2-03`).
- [Observation] BI-80 reference-line preview fix covers the SQL-source preview
  route and disables entrance animation on replaced chart options; retest
  confirms the palette-change case on gmktec (`LH-BI-17-01`).

**gmktec retest 2026-12-19 18:13–18:26 WIB (Carol admin, browser-use on
`f71e767f1`; staging waived by owner) — 4 PASS, 1 FAIL (BI-84 fixed).**
Temporary charts were deleted after verification; dashboard left with original
Wisman chart only. Evidence in `C:\Users\kleop\lake-test\tharreq_evidence\`.
- `LH-BI-16-03` (BI-79) **PASS** (temp chart `u_1f8d6601` deleted):
  `qa_bi79_world` (21 countries) → Region map, World — countries, Region column
  `negara`, Value sum `kunjungan`, limit 20. Builder preview showed "Some rows
  were left out: this chart shows at most 20 rows." and "Showing the first 20
  groups" (not `20 groups` as complete). Saved tile shows the fixed sentence
  and dashboard API result has rowsLen 20, `truncated:true`,
  `truncatedLimit:20`. Evidence `LH-BI-16-03_builder_preview.png`,
  `LH-BI-16-03_saved_tile.png`.
- `LH-BI-17-02` (BI-79) **PASS** (temp chart `u_66099599` deleted):
  `qa_bi79_dates` Line, X `tanggal`, Value sum `nilai`, limit 20, order none.
  Preview API returned 20 rows strictly ascending `2026-11-01` (110),
  `2026-11-02` (120), … `2026-11-20` (300), `truncated:true`,
  `truncatedLimit:20`; builder note shows truncation; saved dashboard result
  first/last rows and rowCount/truncated confirm chronological order and tile
  shows the truncation sentence. Evidence `LH-BI-17-02_builder_preview.png`,
  `LH-BI-17-02_saved_tile.png`.
- `LH-BI-17-03` (BI-79) **PASS** (temp chart `u_4a7ef49e` deleted):
  `qa_bi79_points` Scatter, dimension `kota`, X metric sum `penjualan`, Y
  metric sum `kunjungan`, clusters on, 3 groups. Preview API request included
  `clusters:{"k":3}`, `limit:20`; response rows length 20, `clusterRows` length
  30, `truncated:true`, `truncatedLimit:20`; preview/tile text "Clusters of
  all 30 points; the first 20 shown." plus max-20 truncation sentence; legend
  entries wrapped and fully visible (`Cluster 1 (n = 13; x̄ = 184, ȳ = 78)`,
  `Cluster 2 (n = 9; x̄ = 265, ȳ = 148)`, `Cluster 3 (n = 8; x̄ = 168, ȳ = 153)`).
  Evidence `LH-BI-17-03_builder_clusters_preview.png`,
  `LH-BI-17-03_legend_closeup.png`, `LH-BI-17-03_saved_tile.png`.
- `LH-BI-17-01` (BI-80) **PASS** (temp chart `u_1a38c911` deleted):
  `mart_wisman` Bar, X `negara`, Value sum `jumlah`, limit 20; Style number
  format Currency compact, decimals 2, currency IDR symbol Rp. Builder Y-axis
  labels `Rp 1,80 M`, `Rp 1,50 M`, `Rp 1,20 M`, `Rp 900,00 K`, `Rp 600,00 K`,
  `Rp 300,00 K`, `Rp 0,00` (commas); reference line kind A value 1000000 label
  `Target` rendered dashed orange across full plot with label `Target Rp 1,00
  M`; after palette Default → Bright line stayed full at same y/value/label,
  350 ms and 2 s screenshots byte-identical; saved definition
  `colors.palette="bright"`, `referenceLines:[{"label":"Target","value":1000000}]`;
  reader tile shows same Y-axis and full-width reference line with Target Rp
  1,00 M. Evidence `LH-BI-17-01_builder_rupiah_compact.png`,
  `LH-BI-17-01_builder_reference_line_before_palette.png`,
  `LH-BI-17-01_builder_palette_change_350ms.png`,
  `LH-BI-17-01_builder_after_palette_bright.png`,
  `LH-BI-17-01_saved_tile.png`, `LH-BI-17-01_saved_tile_full.png`,
  `LH-BI-17-01_zoom_axis_labels.png`, `LH-BI-17-01_zoom_target_label.png`.
- `LH-BI-2-03` (BI-84) **FAIL initially — real ClickHouse SQL bug**: builder on
  `qa_bi84_daily` KPI Value sum `kunjungan`, Compare with Previous period / Date
  column `tanggal` / Period Month. `POST /api/dashboard/specs/preview` returned
  200 with `result.error` "This chart could not be loaded."/`errorId
  "1ea33c2a43"` (also refs 45d31f38cd, 80c9069258, d18473f516, a733651c22,
  234c5f8605); Create chart error ref `cee7a59013`; no chart created. API logs:
  raw ClickHouse code 215 `NOT_AN_AGGREGATE`: `Column
  'serving.qa_bi84_daily.tanggal' is not under aggregate function and not in
  GROUP BY keys` in `SELECT date_trunc('month', tanggal) AS tanggal,
  round(sum(kunjungan), 6) AS v FROM serving.qa_bi84_daily WHERE
  date_trunc('month', tanggal) IS NOT NULL GROUP BY date_trunc('month',
  tanggal)` — the SELECT alias `tanggal` shadowed the source column in
  WHERE/GROUP BY on ClickHouse 26.8. Evidence
  `LH-BI-2-03_builder_kpi_value.png`,
  `LH-BI-2-03_builder_prev_period.png`,
  `LH-BI-2-03_builder_create_db_error.png`.
- **Review fix for BI-84 (`2b0db6cc3`)**: `kpi_trend_sql` now aggregates under
  a distinct `__bi_kpi_bucket` alias and projects it to the requested date
  column name one layer above (`__f`/`__s_proj`), so the source column is never
  shadowed in WHERE/GROUP BY; updated the timestamp-week/timestamp-month and
  `seen_at` SQL shape tests and added an assertion that the grouped alias is
  not the source column. `cargo test -p lakehouse-bi --lib` — 687 pass, 0 fail,
  4 ignored; `cargo fmt --all -- --check` — clean. Deployed to gmktec at
  `2b0db6cc3`; preview smoke as Carol for both previous/last_year returned
  HTTP 200 with columns `tanggal,v,__span_v,__partial,__span_short,__span_days`,
  grain month, no `result.error`: 2026-11-01 `v=40250,__span_v=25840,__partial=0`;
  2026-12-01 `v=26030,__span_v=26030,__partial=1,__span_days=19`; last_year
  includes 2025-12-01 `v=38770,__span_v=24130` and 2026-12-01 partial.
  Fixture facts from the failed run: `qa_bi84_daily`
  columns `tanggal Date`, `kunjungan UInt32`; 749 rows 2024-12-01..2026-12-19;
  ClickHouse `toDate(now('Asia/Jakarta'))` = 2026-12-19.
- **BI-84 browser retest 2026-12-19 19:35–19:38 WIB (Carol admin on
  `2b0db6cc3`, same product SQL code as `9e3bcd17b`) — PASS.** Evidence:
  `LH-BI-2-03_retest_builder_prev_period.png`,
  `LH-BI-2-03_retest_saved_tile_prev_period.png`,
  `LH-BI-2-03_retest_tile_prev_period_closeup.png`,
  `LH-BI-2-03_retest_builder_yoy.png`,
  `LH-BI-2-03_retest_saved_tile_yoy.png`,
  `LH-BI-2-03_retest_reloaded_tiles.png`,
  `LH-BI-2-03_retest_tile_yoy_closeup.png`,
  `LH-BI-2-03_retest_network_evidence.txt`.
  - Previous-period KPI (`POST /api/dashboard/specs/preview` → 200, compare
    `{"kind":"previous","dateColumn":"tanggal","period":"month"}`):
    columns `tanggal,v,__span_v,__partial,__span_short,__span_days`,
    grain month; 2026-11-01 `v=40250,__span_v=25840,__partial=0,__span_days=19`;
    2026-12-01 `v=26030,__span_v=26030,__partial=1,__span_short=0,__span_days=19`.
    Builder preview showed `26,030`, `Dec 2026 · partial`,
    `+190 (+0.7%) vs Nov 2026`; saved via `POST /api/dashboard/specs` → 200,
    chart `u_df7ba87c` (no DB error); reader tile persisted `26,030`,
    `Dec 2026 · partial`, `↑ +190 (+0.7%) vs Nov 2026`; no `-35.3%`.
  - Same-period-last-year second KPI (preview → 200, compare
    `{"kind":"last_year","dateColumn":"tanggal","period":"month"}`):
    2025-12-01 `v=38770,__span_v=24130,__partial=0,__span_days=19`; 2026-11-01
    `40250/25840/0`; 2026-12-01 `26030/26030/partial=1`; builder preview and
    saved tile `u_aa981298` (reloaded) showed `26,030`,
    `Dec 2026 · partial`, `↑ +1,900 (+7.9%) vs Dec 2025` and
    `+190 (+0.7%) vs Nov 2026`; no `-32.9%` or `-35.3%`.
  - Cleanup: both temporary KPI charts deleted; board left with original
    Wisman chart only; paused RPT subscription `bae15aad-...` confirmed
    `paused:true, consecutiveFailures:5`, pausedReason unchanged.

## Final verification (2026-12-19)

- Full local Rust run on `3b83f56b3` (`cargo fmt --all -- --check`,
  `cargo clippy --workspace --all-targets --all-features -- -D warnings`,
  `cargo test --workspace`, log `/tmp/opencode/tharreq-full-verification-final2.log`):
  fmt and clippy passed; all workspace suites green except
  `lakehouse-api --test it` **2,278 passed / 2 failed / 6 ignored**. The two
  failures were caused by the Tharreq AI-47/AI-44 changes:
  - `ai_ask_back_turn::an_ask_after_a_lookup_followed_by_a_query_is_still_refused`
    still expected the pre-AI-47 answer without the fixed no-match sentence
    that `9e3bcd17b` now prepends when the model omitted it.
  - `ai_build_tool_list::the_offered_tools_of_a_build_turn_fit_a_small_context`
    measured 60,063 characters against the 60,000-character bar after
    AI-44/AI-47 added the schedule-default and metric-lookup wording to the
    tool schemas.
- Fix `bd7d65993` (on final tree): align the late-ask test expectation with
  AI-47 (QA `LH-BI-2-07`); trim the AI-47 `run_sql` description and AI-44
  schedule-default description without losing the rules, and update
  `tests/fixtures/tool_schemas.json`.
- Re-run on the final commit:
  - `cargo fmt --all -- --check` -> clean.
  - `cargo test -p lakehouse-api --lib tool_schemas_snapshot_is_byte_identical`
    -> 1 passed, 0 failed.
  - `cargo test -p lakehouse-api --test it ai_build_tool_list::the_offered_tools_of_a_build_turn_fit_a_small_context`
    -> 1 passed, 0 failed (offered tools now under the 60,000-char bar).
  - `cargo test -p lakehouse-api --test it ai_ask_back_turn::` -> 14 passed,
    0 failed (including the fixed late-ask test and AI-47 preamble tests).
  - `cargo test -p lakehouse-api --test it ai_prompt_size::` -> 1 passed,
    1 ignored; `ai_sql_help::` -> 30 passed, 0 failed.
- Bluefin was unreachable during the final run (SSH timeout under load); the
  full workspace test on the final commit ran in PR CI: **51 checks passed,
  1 skipped (`Site`), 0 failed; required `ci-required` success**. PR #882
  merged to `main` at `23c8852a2` (2026-12-19). Frontend scoped suites/lint
  and the Python import guards from earlier handoffs remain unchanged by this
  final Rust-only commit.

## Out of scope

- `SEC-108` and the other 14 "Dulu tanpa owner, sekarang Evan" tickets; they
  start in the next batch unless the owner pulls `SEC-108` forward.
- New feature screens, redesigns, or a staging deployment.
- `BI-86`/other main-branch work already merged before this batch.
