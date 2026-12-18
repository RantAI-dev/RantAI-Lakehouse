# SRC-80: after a resume, the lag counts from the resume

Backlog: `SRC-80` (P2, Task). QA source: staging retest of 2026-12-18
(found while retesting `LH-SRC-4-16` and `LH-SRC-4-17`). Base:
`origin/main` at `91715b03a`. Branch: `fix/src-80-lag-counts-from-resume`.
One PR.

## What QA saw

On staging, a PostgreSQL change-capture connector went like this:

- Its last applied change and last heartbeat were at about 02:58 UTC.
- A person paused it at 03:43:03 and resumed it at about 06:01:25. The
  lag limit was 15 min.
- From 06:01:25 the console read "up to date": backlog 0, Kafka Connect
  running, and not yet silent, because silence counts from the resume.
- At 06:04:30, three minutes after the resume, the read became **"behind
  11153 s"**: 186 minutes, counted from about 02:58.
- At 06:04:42 a `connector_lag` webhook was delivered: "change capture of
  public.qa_orders is 186 min behind the source, over the limit of 15 min".
- "Back under" came at 06:16:13, after Kafka Connect was restarted and the
  heartbeat came back.
- A MySQL connector that was not paused read 2 s at the same moment.

The feature page (`docs/core/features/databases-and-change-capture.md`,
Limits, "A pause is not lag") promises: "After a resume the lag counts from
the resume." The 2 h 18 min pause was counted as lag, and the alert was a
false one.

## Cause (planner, read at `91715b03a`)

`rust/crates/lakehouse-api/src/capture_lag.rs`:

- `silence()` (line ~62) already counts the silence from
  `max(heartbeat_at, resumed_at)` and stores that time as `Silence.since`.
  That is why silence only began three minutes after the resume.
- `table_lag()` (line ~123), however, takes the **number** of a silent
  capture from `silent.heartbeat_at`:
  `last_source_ts.map_or(silent.heartbeat_at, |c| c.max(silent.heartbeat_at))`.
  The heartbeat was from before the pause, so the pause was counted.
  The console's own "No sign of life since …" already shows
  `silent.since` (`routes/capture_lag.rs` `read_lag`), so the time and the
  number disagree today.
- The same hole exists without silence. In the "behind" branch the anchor
  is `max(last_source_ts, caught_up_at)`. A table resumed and then stopped
  (Kafka Connect not running) before any new "caught up" report reads
  behind by the whole pause.
- "Not known since": `alert_step` → `unknown_longest` counts its seconds
  from `observed_at`. That can be before the pause, so a resume followed by
  an orchestrator outage would cross the limit with the pause counted.

## Decisions (made; not the developer's to change)

- **D1. No number counts time before the last resume.** Every time a lag
  number or a "not known" age is counted from is floored at the
  connector's last resume (`capture_resumed_at`, already read as
  `CaptureHeartbeat.last_resume`):
  - **a) Silent:** anchor = `max(last_source_ts, silent.since)`, not
    `silent.heartbeat_at`.
  - **b) Behind (not silent):** anchor = `max(last_source_ts, caught_up_at,
    resumed_at)`. A table with none of the three stays "not known yet",
    as today.
  - **c) Not known since:** the staleness test stays on `observed_at`
    (`now - observed_at > STALE_AFTER`, unchanged). The reported time
    becomes `since = max(observed_at, resumed_at)`. The console then reads
    "Not known since <resume time>", and the alert's age counts from there.
- **D2. `Silence` keeps both fields.** `heartbeat_at` is still the last
  heartbeat, for whoever reads it. Only the anchor in D1a changes.
- **D3. The resume reaches the pure functions as a parameter.**
  - `table_lag` and `tables_lag` take `resumed_at: Option<OffsetDateTime>`.
  - Both callers in `routes/capture_lag.rs` pass `heartbeat.last_resume`:
    `evaluate`, through `observe`, and `read_lag`.
  - `observe` already reads the heartbeat inside `stored_silence`. Change
    that helper to return the resume too, or read it once and pass it on.
    No second query per post is wanted.
  - Nothing reads a clock in `capture_lag.rs`. The module rule is that
    every time is a parameter.
- **D4. No migration, no console change, no new word.** The contract
  (`TableLag` JSON) is unchanged.
- **D5. Docs.**
  - Feature page, Limits, "A pause is not lag": add that this also holds
    for a silent capture and for "Not known since". The age counts from the
    resume at the earliest. Cite `SRC-80`.
  - Module doc of `capture_lag.rs`, "A silent source": correct "behind by
    the time since its last applied change or that heartbeat, whichever is
    later". It now counts from the later of the last applied change and the
    silence's start, which is the heartbeat or the resume.

## Anchors (verified at `91715b03a`)

- `rust/crates/lakehouse-api/src/capture_lag.rs`:
  - module doc, lines 11–18;
  - `silence` ~59–71;
  - `table_lag` ~103–139;
  - `tables_lag` ~150–165;
  - `unknown_longest` ~246;
  - tests from ~315, including `a_silent_capture_is_behind_even_with_nothing_waiting`
    and `silence_needs_a_heartbeat_and_does_not_count_a_pause`.
- `rust/crates/lakehouse-api/src/routes/capture_lag.rs`:
  - `stored_silence` ~164;
  - `observe` ~211;
  - `evaluate` ~280 (`tables_lag` at ~302);
  - `read_lag` ~483 (`tables_lag` at ~503);
  - sqlx test `the_change_capture_read_words_each_tables_lag_and_never_invents_one`
    ~1108.
- `rust/crates/lakehouse-store/src/capture_lag.rs`: `CaptureHeartbeat`
  ~170, `get_heartbeat` ~185 (no change expected).
- `docs/core/features/databases-and-change-capture.md`, Limits, "A pause is
  not lag" (~193).

## Tasks

1. **Floor every anchor at the last resume** (`capture_lag.rs`, D1–D3).
   Unit tests, with names as full sentences:
   - The QA case. Heartbeat and last change at 0, resumed at 9 000, now
     9 400, silent. The read is **Behind 400**, not 9 400, and `alert_step`
     with a 15-minute limit returns `Nothing`.
   - Not silent, `running = false`, `caught_up_at` 0, resumed at 9 000,
     now 9 100. The read is Behind 100.
   - Not known since: `observed_at` 0, resumed at 9 000, now 9 300. The read
     is `NotKnownSince { since: 9 000 }`. With a 1-minute limit,
     `alert_step` crosses with 300 s, not 9 300 s.
   - No resume (`None`): every existing test keeps its expected value. The
     existing tests get `None` for the new parameter and nothing else.
   - A change after the resume still counts from that change:
     `last_source_ts` 9 200, resumed at 9 000, silent, now 9 500. The read is
     Behind 300.

   Acceptance: `cargo test -p lakehouse-api capture_lag` in CI. Do **not**
   run cargo on the VM (see Build rules).
2. **Pass the resume from the routes** (`routes/capture_lag.rs`, D3). Add
   one sqlx test next to the existing read test:
   - Set up a connector with a heartbeat and a last change at
     T−3 h, `capture_resumed_at` at T−4 min, and a lag limit of 15 min.
   - Post an observation with backlog 0 at T.
   - The table reads behind by about 4 minutes, at most 5 minutes, not 3 h.
   - No lag alert opens: `get_lag_limit(..).open` stays false.

   Use the fixtures the existing tests in that module use. If a fixture
   cannot set `capture_resumed_at`, set it with a targeted `UPDATE`
   in the test.
3. **Docs** (D5): the feature page line and the module doc.

## Build rules (owner, standing)

- **No `cargo build`, `check`, `clippy` or `test` on this VM.** CI runs them
  on the PR. Write the code carefully and say *not verified locally* in the
  handoff.
- One task per commit, in order. PR titles and commit subjects start with
  `SRC-80`. Commit bodies end with
  `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>` only if Opus
  wrote them. The developer uses its own trailer.
- No real hosts, IPs or people's names in code, docs or commits. The QA
  times above are fine; the staging address is not.

## Out of scope

- Why the PostgreSQL capture stayed silent after the laptop source
  restarted until Kafka Connect itself was restarted. That is the Debezium
  side. Note it if the code shows something, but do not fix it here.
- An alert that is already open when a person pauses stays open while
  paused (observation from `LH-SRC-4-16`). This is not changed here.
- The console's health badge.

## Handoff

### Slice 1 (developer, Sonnet 5.5)

Commits on `fix/src-80-lag-counts-from-resume`, after `1931f8a28`:

1. `SRC-80 fix(api): no lag number counts time before the last resume`. This
   commit holds tasks 1 and the caller changes of task 2 together: changing
   the signatures of `table_lag`/`tables_lag` forces the callers to change in
   the same commit to compile.
2. `SRC-80 test(api): a resumed capture reads behind from the resume and raises no alert`
   (task 2's sqlx test).
3. `SRC-80 docs: ...` (task 3, and this handoff).

What changed, per decision:

- D1a: silent anchor is `max(last_source_ts, silent.since)`.
- D1b: behind anchor is the later of last change / caught-up, then floored
  at the resume; a table with neither stays "not known yet".
- D1c: staleness still tests `observed_at`; `NotKnownSince.since` is
  `max(observed_at, resumed_at)`.
- D2: `Silence` unchanged.
- D3: `table_lag` and `tables_lag` take `resumed_at` before `now`.
  `stored_silence` returns `(Option<Silence>, Option<OffsetDateTime>)` from its
  one heartbeat read; `evaluate` takes that pair as one parameter (a plain
  extra argument would make 8, over clippy's `too_many_arguments` limit of 7);
  `read_lag` passes `heartbeat.last_resume`. No second query.
- D4: no migration, no console or contract change.
- D5: module doc of `capture_lag.rs` ("A silent source" corrected, a section
  "A pause is not lag" added) and the feature page Limits line.

Tests added (unit, `capture_lag.rs`): the QA case (silent, Behind 400, no
alert at 15 min); a stopped table resumed (Behind 100); not known since the
resume (`since` 9 000, crossing with 300 s at a 1-minute limit); a change after
the resume still counts from the change (Behind 300). Existing tests got `None`
for the new parameter and nothing else. sqlx test in `routes/capture_lag.rs`:
`a_resumed_capture_is_behind_by_the_time_since_the_resume_and_raises_no_alert`
(seeds the heartbeat and last change at -3 h and `capture_resumed_at` at -4 min
with `UPDATE`, so no earlier post opens an alert).

Fix after PR #877 CI: rustfmt layout of the `evaluate` and `tables_lag` calls
and `assert_eq!` instead of `assert!(..is_empty())` (clippy `assert_is_empty`);
still not run locally.

Verification: cargo not run locally (owner rule); not verified. CI runs
`cargo test -p lakehouse-api capture_lag`, fmt and clippy. Formatting was done
by hand in rustfmt style. Skipped: nothing from the plan.


## Review

(planner appends here)

### Review round 1 (planner, 2026-12-18, head `3866e442a`)

Diff read against D1–D5 and AGENTS.md. No `BLOCKER`, no `SHOULD-FIX`.

- D1a/b/c are each in `table_lag`, and the QA case is a unit test (Behind 400, no alert at 15 min).
- `NotKnownSince` still tests staleness on `observed_at`; only `since` is floored.
- `evaluate` takes `(silent, resumed_at)` as one tuple parameter, which keeps it under clippy's
  argument limit. The comment at the site says why. Accepted as a reading of D3: the pair is
  exactly what `stored_silence` returns.
- sqlx test: the helpers (`harness`, `cdc_connector`, `post`, `call`, `open_flag`,
  `deliveries`) exist in the module. `public.orders` is a selected table, and
  `record_last_change` upserts. The silence (heartbeat 3 h old, resume 4 min ago) keeps the
  `backlog: 0` post from recording a caught-up time, so the read is behind by 240–300 s.
- Line widths are checked by hand (the `read_lag` call is 99 columns).
- Not verified locally: cargo is never run on this VM (owner rule). CI on the PR is the check.
