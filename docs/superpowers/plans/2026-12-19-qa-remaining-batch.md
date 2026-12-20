# QA fixes 2026-12-18: remaining fifteen tickets (P1/P2/P3)

Base: `fix/qa-tharreq-20261219` at `3b83f56b3`; merged as
[PR #884](https://github.com/RantAI-dev/RantAI-Lakehouse/pull/884) on
2026-12-20 (merge commit `961a330b0`) after full CI green (50 passed,
1 skipped, 0 failed; all required checks passed) with 21/22 batch QA cases
passing on gmktec (the one blocked case is upstream AI HTTP 402; staging
waived by product owner, gmktec acceptance). Integration branch
`fix/qa-remaining-20261219`. Each track works on its own branch off the plan
commit; the orchestrator reviews, merges tracks one at a time, deploys gmktec
(and builds/tests on bluefin where useful), runs browser/API retests, records
Lark, and opens the PR to `main` when the batch is green.

Planner/reviewer: orchestrating agent. Developer agents: DeepSeek V4.1 Flash
(`opencode-go/deepseek-v4.1-flash`, variant `high`) via T3, with bluefin
available for builds/tests. These are existing-screen bug fixes, not screen
revamps, so the console-design exception in `AGENTS.md` does not apply.

The tickets are the "Dulu tanpa owner, sekarang Evan (15)" table in
`/home/shiro/rantai/review/tickets-evan-20261218.md`; each row is in
`docs/core/BACKLOG.md`. `WEB-26` was already fixed in the Evan batch
(`b388b768d`, merged in PR #880): palette Recent is keyed per user
(`rantai-recent-pages:<userId>`) and Home skips `/api/dashboard/fields`
without `dashboard:read`; verify and mark it done with the docs update rather
than editing it again.

| Ticket | Prio | Feature / QA | Branch | Layer |
|---|---|---|---|---|
| `SEC-108` | P1 | `SEC-15` · `LH-SEC-15-07` | `fix/qa-rem-auth` | API + console |
| `SEC-112` | P2 | `WEB-15` · `LH-WEB-15-04` | `fix/qa-rem-auth` | console/Next config |
| `ADM-27` | P3 | `ADM-11` · `LH-ADM-11-05` | `fix/qa-rem-auth` | API + console |
| `ADM-28` | P2 | `ADM-11/12/16` · `LH-ADM-11-06`, `-16-03`, `-16-06`, `-12-03`, `-12-05` | `fix/qa-rem-auth` | API + console |
| `ADM-29` | P3 | `SEC-5`/`ADM-19` · `LH-SEC-5-01`, `LH-ADM-19-02` | `fix/qa-rem-auth` | API + console |
| `ADM-30` | P3 | `ADM-16` · `LH-EXTRA-06` | `fix/qa-rem-admin` | API + console |
| `UX-13` | P3 | `ADM-18` · `LH-EXTRA-02` | `fix/qa-rem-admin` | console |
| `BI-78` | P2 | `BI-59`/`BI-14` · `TC-1723`, `LH-DATA-13-02`, `LH-BI-59-01` | `fix/qa-rem-dash` | console |
| `BI-82` | P3 | `BI-58` · `LH-BI-58-01` | `fix/qa-rem-dash` | console |
| `BI-83` | P3 | `BI-62` · `LH-BI-62-01` | `fix/qa-rem-dash` | console |
| `GOV-29` | P3 | `GOV-27` · `LH-GOV-7-02`, `LH-GOV-7-04` | `fix/qa-rem-data-gov` | API + console |
| `SRC-79` | P3 | `SEC-15` · connector edit review findings | `fix/qa-rem-data-gov` | console |
| `AI-48` | P2 | `AI-33` · `LH-AI-33-01` | `fix/qa-rem-ai` | API + console |
| `AI-51` | P3 | `WEB-17` · `LH-WEB-17-03` | `fix/qa-rem-ai` | API + console |

## Decisions (planner)

### `SEC-108`: Kafka bootstrap internal addresses

- Validate every Kafka connector bootstrap server with the existing
  `resolve_checked` guard when the connector is saved (and on credential/
  endpoint changes), not only for REST/database connectors. Cover
  `host:port`, comma-separated bootstrap lists, bracketed IPv6 `[::1]:9092`,
  bare `::1` and encoded decimal forms; a refused address answers the standard
  internal-address refusal without persisting the connector. Re-check the
  bootstrap addresses before an ingest load dials them (fail closed).
- Bare `::1` must be parsed as an address or refused with the standard
  internal-address message, never `could not resolve host ":"`; preserve
  valid public broker hosts/ports and IPv6 syntax.
- Add Rust route/validation tests and console/wizard coverage for Kafka.

### `SEC-112`: security headers

- Set `poweredByHeader: false` in `next.config.*` (no `x-powered-by`).
- Add `X-Content-Type-Options: nosniff` and `Referrer-Policy`
  (`strict-origin-when-cross-origin`) to console HTML responses while keeping
  the existing CSP with `frame-ancestors 'none'`; verify `/login`, `/`, and
  embedded/API responses that should carry them. Add a config/header test and
  browser Network check on gmktec.

### `ADM-27`: wrong current password response

- `POST /api/auth/change-password` (and the identity password-change route if
  separate) with a wrong current password answers `400` with the fixed sentence
  `The current password is not right.` — never `401 invalid_or_expired` that
  makes a valid session look expired. The session remains valid; the console
  shows the inline refusal, not a sign-out. Add API and console tests.

### `ADM-28`: refused sign-ins in audit + honest SSO notice

- Write audit events for refused sign-ins that currently only reach the server
  log: SSO sign-in of a deactivated user, SSO callback with forged state,
  replayed code, and unknown OIDC subject with no linked account. Include the
  target username/user id/role where known (`auth.login_locked` names its target
  user; a denied invite records username/role), fixed outcome/reason text with
  no tokens, secrets or provider error text.
- Remove the misleading second server-log reason `"id token verification
  failed"` when the real refusal is already known. The sign-in page must show
  a fixed honest sentence for the SSO refusal (not only a generic "single
  sign-on did not complete"); no secret/upstream text.
- Cover each refusal path in Rust route/auth audit tests and a console notice
  test; retest with browser + audit log on gmktec.

### `ADM-29`: record session client IP

- Record the client IP when a session is created (API side) from the
  deployment's proxy headers (`X-Forwarded-For`/`X-Real-IP` as configured for
  the Next proxy), normalizing IPv4/IPv6; store `created_ip` so
  `GET /api/auth/sessions` returns `createdIp` non-null for proxied requests.
  Do not invent an IP when no trustworthy client address is present; keep a
  clear “Not recorded” only for genuinely unknown local/direct requests.
- The Users → Sessions tab displays the recorded IP; tests cover proxy header,
  IPv6/mapped address normalization, and fallback. Verify on gmktec through
  the reverse proxy.

### `ADM-30`: tenants add member / remove confirmation

- Tenants page row menu gains **Add member** (pick an active console user not
  already in the tenant, add through the existing identity/tenant API; report
  refusal honestly). **Remove from tenant** opens a confirmation dialog naming
  the user and tenant; a user's last tenant cannot be removed — the action is
  disabled/omitted with the API also refusing without side effects.
- Cover the row menu, add/remove flows and last-tenant guard in console tests
  and API tests; verify on gmktec as admin.

### `UX-13`: Users copy actions over plain HTTP

- The Users row-menu Copy email / Copy username / Copy user ID actions must
  copy the value even when `navigator.clipboard` is unavailable (plain HTTP,
  e.g. gmktec dev), using a selection/execCommand fallback, and show a clear
  success toast or an honest failure (never silent). Inline copy buttons keep
  working; user id is copyable from the row menu. Add tests with clipboard
  present and absent/http.

### `BI-78`: `/dashboards?board=` links and sidebar entry

- Make every link that means a board use `/dashboards/<id>` (column lineage
  Charts and dashboards panel, Bronze column dependent dashboards, etc.), and
  make `/dashboards?board=<id>` resolve to that board (honouring the parameter
  or redirecting), not the last viewed board.
- The sidebar **Dashboards** item opens the Dashboards list `/dashboards`
  (no last-board title/label), per `BI-59`; update navigation/tests. Ensure
  direct `/dashboards/<id>` still opens the right board; retest all three
  surfaces on gmktec.

### `BI-82`: Chart Builder data source input and date Use roles

- The Data source picker in Chart Builder accepts typing/search to filter a
  long mart list (keeping keyboard/combobox accessibility) and selects the
  matching mart.
- The one-click **Use** action on a date column offers the meaningful
  date-column roles (e.g. X axis/date dimension, breakdown/date group as
  applicable), not only “Use as filter”; choosing a role applies it. Add
  console tests for typing/filtering, keyboard selection and each date role.

### `BI-83`: Dashboards New → Report

- **New → Report** on `/dashboards` navigates to the report editor/new-report
  flow the same way the Reports tab's **New report** does (creates or opens a
  new report as designed), with no dead two-click behavior; keep the Reports
  tab path working. Add a console test asserting navigation/request and retest
  on gmktec.

### `GOV-29`: hide pre-filter mart row counts

- For a caller with a row-filter policy, the chart builder data-source picker
  and the assistant's DATA MAP/answer must not reveal a mart's unfiltered row
  count (e.g. `mart_wisman · 720` when the role sees 660). Show the
  policy-visible count when it can be measured honestly, or omit the count
  when it cannot; never leak the raw table count. Cover the API/assistant and
  console picker with restricted-role tests; verify as a row-filtered role on
  gmktec.

### `SRC-79`: Edit connector Review step and empty header name

- On the Edit connector Records path, the Review / Confirm changes step shows
  the summary of changed fields (not an empty step) for the connector being
  edited. An empty header name gives an inline validation reason and disables
  **Next** with the reason explained (no silent disabled button). Add console
  tests for the review summary and header validation; verify in the connector
  edit flow.

### `AI-48`: never invent engine errors in Copilot prose

- When `run_sql` (or another tool) fails with the fixed tool sentence and
  reference id, the assistant's answer may only repeat what the tool result
  says — never names such as “ClickHouse returned UNKNOWN_TABLE” that the tool
  did not return. Tighten the shared prompt rules and add a post-answer guard
  (or a forbidden-token repair/refusal through the existing citation/repair
  mechanism) so fabricated engine/database error names do not ship. Add tests
  with a failed `run_sql` mock and live browser/LLM retest on gmktec.

### `AI-51`: read-only pipeline run-log tool for Ask why

- Add a read-only assistant tool under `pipeline:read` to fetch a pipeline
  run's log (bounded and classified; upstream text safety follows the same
  fixed-sentence/reference rule as other tools, no secrets), and expose it to
  the assistant in Ask/Build so “Ask why” on a failed pipeline can read why it
  failed and answer with the real reason instead of saying the log is not
  available. Update tool registry/schema snapshot/prompt size/hash pins and
  console tool-step rendering; add Rust tool tests and retest Ask why on
  gmktec.

## Verification and integration

- Each developer runs only checks for touched languages, in the foreground,
  with shared `CARGO_TARGET_DIR`/bluefin as appropriate and `CARGO_BUILD_JOBS`
  bounded; report exact commands/counts in handoff and *not verified* for
  anything skipped. Full workspace verification runs before PR and review.
- Orchestrator merges tracks into `fix/qa-remaining-20261219`, deploys gmktec,
  sends browser-use/API retest prompts with URL+credentials, records Lark QA
  cases/tasks, and runs full verification before opening a PR to `main` after
  the Tharreq batch is merged.

## Out of scope

- Tharreq batch (already complete, pending merge) and the previously rejected
  `OPS-47` / fixed `BI-86`.
- New feature screens or a staging deployment (staging waived by owner).
- The SSO JIT `app_user_role`/`app_user_tenant` follow-up (separate backlog
  item), unless the owner pulls it into a later batch.

## Handoffs and review

### Track `fix/qa-rem-admin` (ADM-30, UX-13) — merged `b0993fb32`

- `75a69ab89` ADM-30: Tenants row menu **Add member** filters active users
  not already in the tenant and adds through the existing identity endpoint;
  Users **Remove from tenant** asks for confirmation naming user and tenant;
  a last tenant is hidden in the UI, refused `409 A user's last tenant cannot
  be removed.` by the API with a user-row lock and a `refused` audit row.
- `9472ec52d` UX-13: `copyTextWithToast` fallback puts the textarea inside the
  focused modal/menu surface so row-menu copy works over plain HTTP, shows
  success toasts, keeps honest failure toasts.
- Developer checks: `cargo fmt --all -- --check` exit 0; scoped `bun test`
  46 pass / 0 fail (5 files); scoped eslint 0 errors (1 pre-existing warning);
  scoped tsc exit 0. Not verified by developer: Rust compile/clippy/tests.

### Track `fix/qa-rem-dash` (BI-78, BI-82, BI-83) — merged `82f9accd3`

- `7c7557c57` BI-78: every board link uses `/dashboards/<id>`;
  `/dashboards?board=<id>` redirects to `/dashboards/<id>`; `/dashboards`
  renders the Dashboards list (and `/dashboards/browse` stays an alias); the
  sidebar Dashboards row always opens `/dashboards` with its own title.
- `487df71db` BI-82: new accessible `SourcePicker` combobox types/filters the
  mart/SQL list and keeps the chosen source visible; date columns name their
  date roles (X axis date dimension, split date group, filter) and apply them.
- `7ee29248c` BI-83: New → Report navigates explicitly to
  `/dashboards/reports/new`.
- Developer checks: 384 pass / 0 fail across 13 focused test files; eslint
  clean; `cargo fmt --check` exit 0. Not verified: full tsc (pre-existing
  `@tiptap/*` gaps), Rust unchanged, gmktec browser retest.

### Track `fix/qa-rem-data-gov` (GOV-29, SRC-79) — merged `6faae90fd`

- `a48d13bb4` GOV-29: `RowFilterGuard` withholds physical mart counts
  (`rows: null`, `countsWithheld: "row_filter"`) in `/api/dashboard/fields`,
  assistant DATA MAP and mart/overview tools; policies-unreadable/fail-closed
  paths omit counts; console shows "row count hidden" honestly.
- `186bc1652` SRC-79: connector Review includes the Records path so a
  records-path edit shows changes; empty/invalid header gives an inline reason
  and disables Next visibly on edit and create.
- Developer checks: `cargo fmt --all -- --check`; `bun run typecheck`; eslint
  on 13 files; scoped `bun test` 108 pass / 0 fail (6 files). Not verified:
  Rust compile/clippy/tests.
- Merge conflict with BI-82 in `chart-builder.tsx`: resolved by keeping the
  `SourcePicker` and moving GOV-29's withheld count into it via
  `martRowsText` (no conflict markers remain).

### Track `fix/qa-rem-ai` (AI-48, AI-51) — merged `d68e72c99`

- `526ba2e7c` AI-48: prompt rule plus `fabricated_engine_error_names` guard
  compares engine/database error names, `DB::Exception` and `Code: N` against
  tool results; one repair round through the citation request and a final
  `chat_response_body` refusal so fabricated names never ship.
- `294178b3a` AI-51: `get_pipeline_run_logs` read tool under `pipeline:read`
  calls the real `run_logs` handler for scope/not-found/classified failures,
  keeps error lines + newest lines within 40 lines / 400 chars / 5000 chars,
  redacts credentials, updates tool registry/schema snapshot/pins, prompt
  routing and console tool-step rendering.
- Developer checks: `cargo fmt --all -- --check`; 63 pass / 0 fail (2 scoped
  files); eslint on 4 files; prompt hash/size pins recomputed. Not verified by
  developer: Rust compile/clippy/tests, gmktec LLM retest.

### Track `fix/qa-rem-auth` (SEC-108, SEC-112, ADM-27, ADM-28, ADM-29) — merged `18fbdd3ac`

- `3589fe315` SEC-108: every Kafka bootstrap server parses consistently
  (`host:port`, comma lists, bracketed IPv6, bare IPv6 with default 9092) and
  runs through `resolve_checked` on create/save, on a credential dial change
  and before an ingest load (API and Dagster `check_bootstrap_servers`);
  malformed entries fail closed before DNS; decimal/internal forms refused.
- `20ce4d558` SEC-112: `poweredByHeader: false`; console page responses add
  `X-Content-Type-Options: nosniff` and
  `Referrer-Policy: strict-origin-when-cross-origin`; PDF print view keeps
  `no-referrer` and gets nosniff.
- `88af286ca` ADM-27: wrong current password on `POST /api/auth/change-password`
  answers `400 The current password is not right.` and leaves the session
  valid; console test covers inline refusal.
- `4a9db555a` ADM-28: refused SSO callbacks/sign-ins (missing/used callback,
  missing code/state, state mismatch, unknown subject with JIT off, deactivated
  account, locked account target, denied invite username/role) write
  `auth.oidc.login`/`auth.login_locked` audit rows without tokens/emails; the
  misleading second token-verification log is removed; sign-in notice states
  the possible causes honestly.
- `9ae7df335` ADM-29: password and SSO sign-ins store the normalized trusted
  proxy client IP (`X-Forwarded-For`, `X-Real-IP` fallback; IPv4-mapped IPv6
  normalized to IPv4) in `session.created_ip`; genuinely unknown stays null and
  the Sessions tab shows it.
- Handoff note: the child thread completion notice did not include the
  developer's check list; the committed diff was reviewed by the orchestrator
  and compile/test verification is recorded below.

### Orchestrator checks on the merged integration branch

- Merged all five tracks into `fix/qa-remaining-20261219`; only conflict was
  BI-82 vs GOV-29 in `chart-builder.tsx` (resolved as noted above).
- TS focused suites after merge: `bun test` on chart-builder,
  chart-builder-layout, source-picker, mart-marks, dashboard-list-page,
  tenants-page, users-page, sso-notice, proxy and tool-step tests -> **200
  pass, 0 fail, 1468 expects across 10 files**.
- ESLint on all changed TS/TSX files -> 0 errors, 1 pre-existing warning
  (`react-hooks/exhaustive-deps` in `users-page.tsx`).
- Rust full build/tests and Dagster/console gmktec retests: pending.

## Final fixes, verification and QA retests (2026-12-20)

### Code merged after the five tracks

- `5b8afb4db` merged `origin/main` into the branch (includes Tharreq PR #882
  fixes `bd7d65993`/`6b540aecd` and docs PR #883).
- `41b261b7c` (ADM-28): refused deactivated-account audit row omits an
  email-shaped username; test asserts no email/token.
- `0eaf20a3e` (AI-51): mock Dagster run-log events use `timestamp` so the
  bounded-redaction test gets lines.
- `3699787de` (BLD-32 / QA `LH-BLD-2-01`): pipeline detail slow-polls every
  30 s while the tab is visible when no live/launch poll is active, refreshing
  detail and runs so sensor-started runs appear without reload; new test
  `picks up a run a sensor started without a reload...`; pipeline-detail test
  file 35 pass.
- `5b06337e0` / merge `826b8a804` (BLD-29): dropped `PreparedWrite.before` and
  its unused live-count queries; `decide` treats an in-flight non-terminal
  `lakehouse/reupload-root` run on the same job as outstanding (wait, no
  duplicate lag request) and consumes tokens when it succeeds; 4 new Rust
  tests and Dagster tests added.
- `c5a82fc88` / merge `d0cb61224` (BLD-28): capped S1 lag batch drain at
  `deadline + 3s` under 25 s timeout, pruned `settled` cursor lists to active
  6-hour `open_roots`, `-5.0 <=` clock-skew grace on new-pipeline floor, shared
  ISO-Z timestamp parser across `reupload_chain.py`/`maintenance.py`/
  `cdc_apply.py`, `--include-lag-checks` opt-in in `ops/scale`, additive
  `sensorKind` on `/schedule-ticks`.
- `23fa3df6a` (BI-82 / QA `LH-BI-58-01`): date column already used as X axis
  keeps `Use as split (date group)` in its Use menu and applies it by moving
  from X axis to split; test added.
- `2f820835c` (AI-48 / QA `LH-AI-33-01`): guard recognises engine error phrases
  (`unknown expression or function identifier`, `in scope select`, etc.) and
  the final fallback repeats the tool result's own fixed sentence + Reference;
  unit test and integration test updated.
- `093239376` (ci): AI-51 clippy cleanups (`map_or`, literal grouping,
  assertion messages), BLD-28 `too_many_lines` allow with reason, `ClickHouse`
  doc backtick.
- `f45fb970c` (test): bind `trace` in the AI-48 fallback integration test.
- `9abe6aec5` (QA `LH-BLD-1-16`): `formatSql` keeps multi-character SQL
  operators together (`>=`, `<=`, `!=`, `<>`, `::`, `||`, `->`); test added
  (`sql-format.test.ts` 16 pass), fixing Show as SQL printing `HAVING ...
  > = 500`.
- `0ec390716` (ADM-28 / QA `LH-ADM-16-06`): `detail_of` renders a denied invite
  audit row's Detail as `Denied invite for <username> with role(s): <roles>`
  from its stored args; unit test added.
- `77ae059f1` (style): rustfmt of the governance test.
- `26338358a` (ADM-28 / QA `LH-ADM-12-05`): refused `auth.oidc.login` audit row
  Detail now names the provider and a non-email-shaped subject
  (`Single sign-on attempt via provider <provider> for subject <subject>`);
  unit test added.
- `8153e440c` (docs): plan record update.
- `ce3bd487a` (PR #884 CI): fixed the Kafka internal-bootstrap save test
  assertion: `connector.dial` is `NOT NULL DEFAULT '{}'::jsonb`
  (`0033_connector_ingest_spec.sql`), so a refused first save leaves `{}`, not
  NULL; asserts the refused bootstrap servers were not persisted.

### Verification run on the final branch

- gmktec warm worktree `/home/gmktec/rantai/wt-qa-rem-verify` at `77ae059f1`:
  `cargo fmt --all -- --check` exit 0; `CARGO_BUILD_JOBS=8 cargo clippy
  --workspace --all-targets --all-features -- -D warnings` exit 0 (48s), clean.
- Local Rust targeted tests before the final TS/audit follow-ups:
  - `ai_sql_help::a_fabricated_engine_error_name_draft_is_repaired_before_it_ships`
    and `..._that_survives_repair_does_not_ship` -> 2 passed;
  - `engine_error_guard_tests` -> 3 passed (including live phrase test);
  - `batch_drain_ceiling_stays_under_the_sensor_http_timeout` -> 1 passed;
  - BLD-29 new tests (`a_non_terminal_reupload_chain_run_waits...` x2,
    `an_in_flight_reupload_chain_run_waits_then_its_success_consumes_the_change`,
    `a_terminal_unsuccessful_reupload_chain_run_does_not_block_a_lag_run`) ->
    4 passed;
  - `cargo test -p lakehouse-api --lib routes::auth::tests::oidc_callback_refuses_a_deactivated_account_without_creating_one`
    and AI-51 tool tests -> passed;
  - full local `cargo test --workspace` earlier exposed the two failures above
    (AI-47 expected answer and AI-44/AI-47 tool-list size); both fixed in
    `bd7d65993` and verified by PR #882 CI (51 checks green).
- Python guards pass; `py_compile` on touched Dagster/ops files pass.
- gmktec dev stack final product code is `26338358a` (API/Dagster commit
  match; console built at the same tree; health 200 on 8080/3010/3002;
  headers no X-Powered-By, nosniff, strict-origin-when-cross-origin, CSP
  frame-ancestors none; `OIDC_JIT_PROVISIONING` restored to `true` after the
  `LH-ADM-12-05` retest).
- PR #884 CI on the final commit `ce3bd487a`: **50 checks passed, 1 skipped
  (`Site · lint, typecheck, test, build, size`), 0 failed; all required checks
  passed**. The first CI run failed one
  test in partition 6 (`saving_a_kafka_internal_bootstrap_address_is_refused_and_not_persisted`)
  on the wrong `dial IS NULL` assumption, fixed in `ce3bd487a`. PR #884 merged
  to `main` at `961a330b0` (2026-12-20).

### QA retests on gmktec (bluefin DeepSeek high Playwright testers + planner)

- Remaining 14 tickets / 22 QA cases:
  - PASS: `LH-SEC-15-07` (SEC-108), `LH-WEB-15-04` (SEC-112), `LH-ADM-11-05`
    (ADM-27), `LH-ADM-11-06`, `LH-ADM-16-03`, `LH-ADM-16-06`, `LH-ADM-12-03`
    (ADM-28), `LH-SEC-5-01`, `LH-ADM-19-02` (ADM-29), `LH-EXTRA-06` (ADM-30),
    `LH-EXTRA-02` (UX-13), `TC-1723`, `LH-DATA-13-02`, `LH-BI-59-01` (BI-78),
    `LH-BI-58-01` (BI-82), `LH-BI-62-01` (BI-83), `LH-GOV-7-02` (GOV-29),
    `LH-SEC-15-02` (SRC-79), `LH-AI-33-01` (AI-48), `LH-WEB-17-03` (AI-51).
  - **BLOCKED (upstream LLM):** `LH-GOV-7-04` — `/api/ai/chat` returned
    503 AI Copilot unavailable detail `The AI service returned an error
    (HTTP 402). Try again later.` before any answer; picker side already passed.
  - `LH-ADM-12-05` PASS after `26338358a` (JIT temporarily off server-side; SSO
    refused notice, no qa-rem-jit account created; Audit Detail shows
    `Single sign-on attempt via provider oidc:keycloak for subject
    dcb03122-881b-49f3-ae85-5fdfcf863a9b` and JIT-off Reason, no email/token;
    env restored to JIT true afterwards).
- BLD stuck cases:
  - `LH-BLD-1-14` PASS (AC13 text form roundtrip; YAML byte-identical).
  - `LH-BLD-1-15` PASS WITH FINDINGS (left join rows match Query Studio; missing
    side is NULL as BLD-34 UI states; old AC15 text `0/empty` is stale and
    should be updated).
  - `LH-BLD-1-16` PASS after `9abe6aec5` (Show as SQL `>= 500`, Query Studio
    qualified table returns identical aggregate row).
  - `LH-BLD-1-17` PASS (filter all/any vs Query Studio AND/OR).
  - `LH-BLD-1-18` PASS (switch form to SQL; output unchanged; no switch back).
  - `LH-BLD-1-19` PASS (masked author preview/output `***`; Carol preview
    unmasked; output masked in storage).
  - `LH-BLD-1-20` BLOCKED — AI service HTTP 402 on three build-mode attempts.
  - `LH-BLD-1-21` PASS (missing column in form refused at save with fixed
    sentence on Step 1; no pipeline persisted).
  - `LH-BLD-1-22` PASS (published step 2-input pipeline; second pipeline reads
    published Silver; 720 rows identical, EXCEPT 0/0).
  - `LH-BLD-1-23` PASS (Catalog/asset/lineage edges from both inputs).
  - `LH-BLD-1-24` PASS (masked author published table `negara` stored `***` for
    Carol too).
  - `LH-BLD-1-25` PASS (Stop the run on removed column; error names column;
    table keeps last rows).
  - `LH-BLD-1-26` PASS (Allow new columns publish add; remove fails naming
    column; table keeps last version).
  - `LH-BLD-1-27` PASS (blocking quality rule fails run naming rule/threshold;
    table kept; rule history failed run by pipeline and incident opened).
  - `LH-BLD-1-28` PASS (pre-part-3 Take new columns pipeline took new input
    column on rerun).
  - `LH-BLD-1-29` PASS (Assistant create_pipeline confirmation draft has
    published step; detail shows published table).
  - `LH-BLD-1-30` PASS (incremental append + blocking rule: passing rows
    append; failing rows fail naming rule and append nothing).
  - `LH-BLD-2-01` PASS after BLD-32 (page open without reload; sensor run
    appeared at +196s, page updated to Completed/Met/Up to date at +212–244s;
    total insert-to-caught-up 243.7s < 5 min).
  - `LH-BLD-2-02` PASS via unmeasurable-input path (dropped source table wrote
    not_measured; UI pill/Current lag Not measured; note fresh target-lag draft
    shows Met immediately due BLD-37 baseline-seed behavior; literal
    orchestrator-down precondition not exercised).

### Notes / follow-ups

- Temp QA fixtures created on gmktec during blocked-case testing were cleaned
  up after the retests: `.env` restored to `OIDC_JIT_PROVISIONING=true` and API
  recreated; temp Postgres users/policy/roles/pipelines/incidents, Keycloak
  user `qa-rem-jit` and 16 ClickHouse `qab1*` temp tables deleted; existing
  fixtures preserved.
- `LH-BLD-1-15` documentation mismatch fixed in this docs update:
  `docs/core/features/pipeline-joins-and-sql.md` decision 21, Limits and AC2 /
  AC15 now say `NULL` on the missing side (matching BLD-34/UI, ClickHouse 26.8
  and Query Studio).
- `LH-BLD-1-20` and `LH-GOV-7-04` need a retry when the upstream AI service
  stops returning HTTP 402; neither has a product failure.
