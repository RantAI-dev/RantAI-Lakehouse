# SRC-75, SRC-76: a held table and a paused connector are shown as they are

Backlog `SRC-75` (P2) and `SRC-76` (P3). Planner: Opus, 2026-12-18. Base: `origin/main` `c1a94341c` (includes `SRC-73`, PR #872). Anchors were verified at that commit. Branch: `fix/src-75-held-table-honest-run`. Both items ship in one PR: they touch the same run-end and pause code, and each is too small for a PR of its own.

## The findings

- **`SRC-75`**:
  - QA `TC-1698` (Minor, retest 2026-11-26): a column was dropped at the source, so the table was held until a decision. The run still said "succeeded, all tables were processed".
  - QA `LH-SRC-3-09` (HubSpot, retest 2026-12-10, build `0169e794`): the pause itself works (scheduled slots pass without a run, approve-and-resume loads), but six things around it are wrong:
    1. A business-app connector has no manual Pause button. Only change capture has one.
    2. Without a page refresh, the Schema changes tab says "This connector is paused, but there is nothing here to approve … choose a policy other than Pause", although a change is pending.
    3. While paused, the schedule still says "Next run 11:35 (in 5m)".
    4. The run that caused the hold (`246683b3`) ends Succeeded with "Every table was loaded.", but `contacts` was held with 0 rows. This is the same defect as `TC-1698`.
    5. The Pause policy says it "stops the whole connector", yet `companies` still loaded in that run.
    6. The header says "Healthy" while the connector is paused.
- **`SRC-76`**: QA `LH-SRC-11-06` (Minor, 2026-11-04). After 30 failed runs the connector paused correctly. Two Run now runs started around the moment of the pause were accepted, ended failed, and the streak reached 32, while the pause reason says 30.

## Causes (anchors at `c1a94341c`)

| # | Cause | Anchors |
|---|---|---|
| A (findings 4, TC-1698) | A batch run is closed by the run sensor. On Dagster `SUCCESS`, `settle_run(.., true, ..)` always writes `Succeeded` + `EndReason::Completed`, whose phrase is "all tables were processed". The held table's step succeeds on purpose (SRC-8 D7); its attempt is stored as `result='failed'` with `error_class='schema_decision_pending'`, and the log already has "table X: held back, it waits for a schema decision". The end line ignores it. The console label is `END_REASON_LABEL.completed` = "Every table was loaded." | `rust/crates/lakehouse-store/src/connector_run.rs:147`, `:637`, `:752-760`, `:490-495`, `:588-589`; `dagster/dispar_orchestrate/ingest_factory.py:1838-1852`; `src/features/connectors/connector-ingest-panel.tsx:1435-1441` |
| A' | Since SRC-73, a FAILED run's `final_failure` query (`result='failed' AND wait_seconds IS NULL`) also matches a held attempt, so a failed run whose only "failure" was a held table reads `table_failed`. | `connector_run.rs:766-769` |
| B (finding 5) | The pause is written while the held table's own step runs (`ObservationTx::record` sets `paused_at`). Sibling tables already fanned out in that run load normally, because pause is checked once, at run start. The policy text promises more than that. | `src/features/connectors/connector-schema-changes-panel.tsx:36-40`; `rust/crates/lakehouse-store/src/schema_change.rs:558-567`; `ingest_factory.py:1662-1670` |
| C (finding 2) | The Schema changes list is fetched once (`useService(.., [connectorId])`) in a `keepMounted` tab. When the run ends, the page reloads only the connector, so `pausedReason` changes while the list is still the empty one fetched at page load. | `connector-schema-changes-panel.tsx:314-316`, `:329`, `:344-347`, `:61-62`; `src/features/connectors/connector-detail-page.tsx:231-235`, `:492-501` |
| D (finding 3) | `nextRunAt` is shown whenever it is set. The API computes it from the cron and ignores pause. The scheduler itself skips paused connectors (`is_due`). | `connector-ingest-panel.tsx:937-949`; `src/features/connectors/connector-overview.tsx:161-162`; `rust/crates/lakehouse-api/src/routes/connectors.rs:272-283`, `:3310-3318` |
| E (finding 6) | The header renders `HealthBadge` next to the Paused pill. The run that set the hold counted as a success, so health became `healthy`. | `connector-detail-page.tsx:367-369`; `src/components/patterns/status-badge.tsx:139-153`; `rust/crates/lakehouse-store/src/connectors.rs:1832-1859` |
| F (finding 1) | `POST /api/connectors/{id}/pause` works for every connector type (it calls Kafka Connect only for change capture). The only button is in the Change capture tab. Resume already exists for every connector (`PausedNote`). | `rust/crates/lakehouse-api/src/routes/connectors_routes.rs:69-78`; `routes/connector_runs.rs:386-411`; `src/features/connectors/connector-change-capture-panel.tsx:122-163`; `connector-ingest-panel.tsx:1718-1765`; `src/services/clients/connectors.ts:189-201` |
| G (`SRC-76`) | The auto-pause is written when the run sensor counts failure 30, some time after Dagster ended that run. In that gap Run now is accepted (`launch_ingest` checks `paused_at`). `RECORD_RUN_SQL` adds `failure_streak + 1` with no regard to pause. SRC-32 (#252) fixed out-of-order reports only. | `routes/connectors.rs:4303-4309`; `rust/crates/lakehouse-api/src/routes/load_alerts.rs:561-591`; `connectors.rs:1832-1841`, `:1985-2004` |

## Decisions (planner)

- **D1 (A): honest end line, no new end-reason word, no migration.**
  - In `settle_run`'s success branch, count the run's attempts whose last result is held. That means `error_class = 'schema_decision_pending'`, plus `unsupported` if the store already treats it the same way; check before adding it.
  - If any are held, the run stays `Succeeded`/`Completed`, but the last log line reads "run ended: succeeded, N table(s) held for a schema decision" (exact wording for 1 versus N; reuse `end_run_with_line` or equivalent).
  - Status stays Succeeded because the other tables did load and the hold is the policy working. The text must not claim every table loaded.
- **D2 (A, console).** The run panel's label for a completed run whose attempts include a held table reads "Loaded, except N table(s) waiting for a schema decision." in place of "Every table was loaded.".
  - Use what the runs API already returns (attempts / `errorClass`). If the API does not expose it, add the count to the run response (`heldTables: number`, serde camelCase, contract `| undefined` not needed: always present).
  - The developer reports which way it went.
- **D3 (A').** `schema_decision_pending` is excluded from the `final_failure` query, so a held table is never the "table that failed".
- **D4 (B): fix the text, not the behaviour.**
  - Policy line: "Any change holds that table and pauses the connector: no new run starts until someone approves it. Tables already loading in that run finish."
  - Stopping sibling steps mid-run would need a per-step pause check and a new "skipped" outcome. That is out of scope.
- **D5 (C).** The Schema changes list reloads when `pausedReason` changes and when a run ends (the same signal that reloads the connector). No polling.
- **D6 (D).** While `pausedReason` is set, the schedule form and the overview show "No scheduled runs while paused" in place of "Next run …".
  - API: `IngestSpecResponse` sets `next_run_at` to null for a paused connector, so other clients see the truth too.
  - Check the console contract still compiles (`nextRunAt: string | null` already).
- **D7 (E).** The header, the connector list's health column and the home Sources card show a warning "Paused" in place of the health badge while `pausedReason` is set. The stored `health` is not changed: it describes the last runs, and resume shows it again.
- **D8 (F).**
  - A "Pause" button for a connector that does not capture changes sits next to Run now in the ingest panel.
  - It is shown when `!pausedReason` and the caller may manage the connector (same gate as Run now).
  - It calls the existing `pauseConnector` and then reloads the connector. The existing `PausedNote` provides Resume.
  - Confirm dialog text: "Pause this connector? Scheduled runs and Run now stop until you resume it." No API change.
- **D9 (G, `SRC-76`).** In `RECORD_RUN_SQL`, a failure whose run ended at or after the connector's `paused_at` (`paused_at IS NOT NULL AND paused_at <= $3`) does not change `failure_streak` or `health`.
  - The run is still recorded and its alert rules still apply.
  - The streak that caused the auto-pause stays 30, matching the reason text.
  - A success after resume resets it as before.
- **D10.** No assistant change: this is not a BI feature.

## Tasks (one commit each, in this order; the Rust ones sit together)

1. **`SRC-76` (D9).**
   - Change `RECORD_RUN_SQL` and its doc comment.
   - Add a `sqlx::test` in `lakehouse-store` that pauses a connector, then records a failure that ended after `paused_at`: the streak and health are unchanged. A failure that ended before `paused_at` still counts.
   - Acceptance: the test.
2. **`SRC-75` D1 + D3.**
   - Change `settle_run`: the success branch writes the held line; the `final_failure` query excludes held attempts.
   - Store tests:
     - a succeeded run with one held attempt has the held line as its last line and stays `Succeeded`/`Completed`;
     - a succeeded run without one keeps "all tables were processed";
     - a failed run whose only failed attempt is held does not read `table_failed`.
3. **`SRC-75` D6 (API part) + D2 (API part if needed).**
   - `next_run_at` is null when paused, with a route test.
   - Expose `heldTables` only if the existing run response cannot tell. Run `tests/route_auth.rs` only if a route changes (it should not).
4. **`SRC-75` console: D2, D4, D5, D6, D7.**
   - Use labels and texts exactly as written above.
   - Bun tests:
     - the completed label with and without a held table;
     - the schedule line when paused;
     - the header shows Paused, not Healthy, when paused;
     - the schema-changes list reloads when `pausedReason` changes.
5. **`SRC-75` console: D8.**
   - Add the Pause button and its test: shown for a batch connector, hidden for change capture (which keeps its own) and when already paused; calls `pauseConnector`.
6. **Docs.** Update the feature page for connector runs/pause in `docs/core/features/` (whichever page describes the schema-change policy and pause) where it states what Pause does, and add a CHANGELOG line.

## Verification

- CI only. **No local cargo, bun or pytest on this machine** (owner's rule).
- The developer may run `python3 -m py_compile` and `python3 ops/lint/check_intra_package_imports.py` if any Python changes (none is planned).
- CI must be green on the final commit, including the Rust store tests and the frontend job.

## Retest (planner, after merge and deploy)

- **`TC-1698` / `LH-SRC-3-09`.** Repeat on a connector with schema policy Pause:
  - drop or add a column at the source, then Run now;
  - the run's last line names the held table, and the panel does not say "Every table was loaded.";
  - the Schema changes tab shows the pending change without a refresh;
  - the schedule says no runs while paused;
  - the header says Paused;
  - the policy text matches what happened;
  - Pause and Resume buttons work on a batch connector.
  - Use the MySQL/Postgres QA kit, or HubSpot if the SaaS session lends it. Restore the policy afterwards.
- **`LH-SRC-11-06`.** Hard to trigger by hand. Verify with the store test plus one staging check: pause a QA connector by hand, start a run that fails, and confirm `failure_streak` did not change.

## Out of scope

- A per-table pause check inside a running run (D4).
- A new end-reason word or migration.
- Changing the stored `health` on pause.
- SaaS cases `LH-SRC-3-03/04` (the SaaS session retests them).

## Review

Round 1 (planner, head `84300a532`). No `BLOCKER` or `SHOULD-FIX` is open.

- D9 (`SRC-76`): the new `CASE` arm in `RECORD_RUN_SQL` sits after the late-report arms, so a late report keeps its SRC-32 behaviour. The `counted` column now also excludes a failure after the pause, so such a failure can neither re-pause the connector nor raise "N in a row". The failure that writes the pause still counts, because the pause is written after the statement.
  - The developer changed one existing test, `resume_leaves_a_schema_change_pause_alone`, so its runs end before the pause. Its purpose is unchanged and the commit says why.
- D1/D2: `succeeded_end_line` reads `held_tables` through `RUN_COLUMNS`, so the log line and the console label use one count. The count is taken over each table's last attempt, so a table held and then loaded by a retry is not counted. The `format!` only formats the constant column list.
- D3: `error_class IS DISTINCT FROM 'schema_decision_pending'` is bound, not formatted.
- D5: the list is reloaded during render via `useService`'s `reload` (a state bump). The fetch stays in the hook's effect, so this is not a side effect in render.
- D6: `ingest_spec_response` reads pause with `schema_change::is_paused` for GET and both save paths. An id that is gone reads as not paused, and the comment at the site says so.
- D8: the Pause button is hidden for change capture (it keeps its own) and while already paused. It is offered only where `onPaused` is given.
- Left for later, as the developer reported: a run with only an `unsupported` table still says "all tables were processed" (the store treats that class as a failure); the overview's Health tile still shows the stored health while paused. Neither is in the QA findings.

## Handoff

### Slice 1 (the whole PR), developer, 2026-12-18

Branch `fix/src-75-held-table-honest-run`, base `7aa52ebc8` (the plan commit on `c1a94341c`). Anchors re-checked
before each edit; all matched the plan except where noted under "Mismatches".

Commits, in plan order:

| Task | Commit | Subject |
| --- | --- | --- |
| 1 | `d35cd75b4` | SRC-76 fix(store): a failure that ended after the pause leaves the streak alone |
| 2 | `470eaf3cb` | SRC-75 fix(store): a succeeded run says when a table was held |
| 3 | `569353526` | SRC-75 fix(api): no next run while paused, and the run list counts held tables |
| 4 | `e27995479` | SRC-75 fix(console): a held table, a paused schedule and a paused header are shown as they are |
| 5 | `2f58b28b0` | SRC-75 feat(console): Pause for a connector that does not capture changes |
| 6 | `39e56aedc` | SRC-75, SRC-76 docs: what Pause does, the held-table end, and the count after a pause |
| fix | `a665aae76` | SRC-75 fix(api): rustfmt layout of the next-run test closure (CI `Rust · fmt` diff of run 50226705709) |

How each decision went:

- **D1.** `settle_run` split into `succeeded_end_line` and `failed_end`. A success with held tables writes
  `run ended: succeeded, 1 table held for a schema decision` / `N tables held ...`; status and reason stay
  `succeeded`/`completed`. Only `schema_decision_pending` counts: the store treats `unsupported` as an ordinary
  failure class, so it is left out (see "Observed, not changed").
- **D2.** The new-field way: the run list (`GET .../runs`) carries no attempts, and the per-run log is fetched only
  when "Show log" is opened, so the existing data cannot tell. `RunSummary` gains `heldTables` (always present,
  `i64`), computed in `RUN_COLUMNS` as the tables whose last attempt is `schema_decision_pending`; the D1 end line
  reads the same column, so the two cannot disagree. Console: `endReasonLabel` says "Loaded, except N table(s)
  waiting for a schema decision." for `completed` with `heldTables > 0`.
- **D3.** `failed_end`'s final-failure check adds `AND a.error_class IS DISTINCT FROM 'schema_decision_pending'`
  (bound).
- **D4.** Policy line replaced with the plan's text, word for word.
- **D5.** `ConnectorSchemaChangesPanel` takes `runEndedKey`; the page bumps it in a wrapper around `onRunEnded`.
  The panel reloads its list when `pausedReason` or `runEndedKey` changes, by the render-time comparison the page
  already uses for `?tab=` (no effect, no polling).
- **D6.** API: `IngestSpecResponse::new(spec, now, paused)`; one helper `ingest_spec_response` reads the pause with
  the existing `schema_change::is_paused` for the GET and both save paths. Console: "No scheduled runs while
  paused" in the schedule form (when a schedule is saved) and in the overview's Schedule tile hint.
- **D7.** Header, Sources list Health column and home Sources card show the pause in the health badge's place.
  The header and list reuse the existing "Paused: <reason>" warning pill (moved into the badge's slot, so it is not
  shown twice); the home card says "Paused" with an amber dot. Stored health untouched.
- **D8.** `PauseButton` next to Run now, confirm "Pause this connector?" / "Scheduled runs and Run now stop until
  you resume it.", calls `pauseConnector`, then `onPaused` (the page passes `state.reload`). Hidden while paused,
  for a connector that captures changes (`adapter` or `ingestMode` is `cdc`, the page's predicate), and where the
  caller passes no `onPaused` (the create wizard's panel, which cannot show a pause). No API change.
- **D9.** `RECORD_RUN_SQL`: a failure with `paused_at IS NOT NULL AND paused_at <= $3` leaves `failure_streak`,
  `health` and `capture_marked_unhealthy` as they were, and its "counted" column is false, so it reports no streak
  (no repeated-failure alert) and cannot pause again. The run is still recorded and `connector_failure` still goes.
- **D10.** No assistant change.

Tests added or changed:

- Store: `a_failure_that_ended_after_the_pause_leaves_the_streak_alone` (connectors); in connector_run
  `a_succeeded_run_with_a_held_table_says_so_in_its_last_line` (also checks `heldTables` in the list),
  `a_succeeded_run_without_a_held_table_says_all_tables_were_processed`,
  `a_failed_run_whose_only_failed_attempt_is_held_is_not_table_failed`.
  `resume_leaves_a_schema_change_pause_alone` changed: its failures were recorded after the pause and asserted to
  count; they now end before the pause, which keeps what the test is about (rule 2: said in the commit).
- API: unit test `ingest_spec_response_adds_the_next_run` gains the paused case; integration test
  `ingest_run::a_paused_connector_has_no_next_run_and_keeps_its_schedule`; `connector_runs` route test asserts
  `heldTables` is 0. No route added, so `route_auth` untouched.
- Console: held label (ingest panel), schedule line paused/not paused, Pause button (5 cases), header and list
  show no "Healthy" while paused, schema list reloads on pause change and run end. Run fixtures gain
  `heldTables: 0`.

Commands run on this machine (owner's rule: no cargo, bun, pytest or docker here):

```
$ python3 ops/lint/check_intra_package_imports.py
OK: all intra-package dispar_orchestrate imports resolve
```

CI, as seen before this entry:

- Run 50226705709 (head `569353526`): `Rust · fmt` failed on one hunk (the test closure in `routes/connectors.rs`),
  fixed in `a665aae76`.
- Run 50227444291 (head `a665aae76`): `Repo lints` success, `Rust · fmt` success,
  `Frontend · Lint · Typecheck · Test · Build` success. Rust clippy, build and test were **skipped** because the PR
  is a draft (`heavy` is false for drafts in `ci.yml`).

*Not verified:* cargo fmt/clippy/test, bun typecheck/lint/test (no local runs by owner's rule; CI verifies). In
particular Rust clippy and the store/API tests have not run anywhere yet: they run once the PR leaves draft.

Mismatches against the plan:

- Plan cause A cites `connector_run.rs:752-760` for the success branch and `:766-769` for `final_failure`; both
  matched at `c1a94341c`. No plan decision was wrong against the code.
- D2 needed the new field (the plan allowed either way).

Observed, not changed (out of scope, for the planner):

- `unsupported` (a Google Sheet a source cannot load) also succeeds its step on purpose (`ingest_factory.py`
  around `held = {...}`) and is stored as a failed attempt; a succeeded run with only such a table still ends
  "all tables were processed", and a failed run with one still reads `table_failed`.
- The overview's Health tile still shows the stored health while paused; D7 named the header, the list and the
  home card only.
- The run's last line gives the count of held tables, not their names; the line before it ("table X: held back,
  it waits for a schema decision") names each one.
