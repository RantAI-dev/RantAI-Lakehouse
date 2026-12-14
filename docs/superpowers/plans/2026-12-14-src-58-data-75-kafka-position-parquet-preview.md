# SRC-58 and DATA-75: a Kafka topic is not read twice, and a Parquet file with a big first row group can be loaded

Backlog: `SRC-58` (Task, Data, P1), `DATA-75` (Task, Data, P1). Source: QA
`LH-SRC-6-43` and `LH-DATA-17-01`, retests on staging 2026-12-14, build
`staging 6ea222fb`. Base: `origin/main` at `6ea222fb6`. Branch:
`fix/src-58-data-75-kafka-position-parquet-preview`. One PR.

## What QA saw

- **`SRC-58`.** A Kafka connector was given a wrong port, failed as it should,
  and was put back. The next successful run loaded all 130 messages the
  topic still holds again: the Bronze table went from 130 rows to 260. The
  consumer group had no committed offset at the broker any more (why it was
  lost was not proven: Kafka drops the offsets of an idle group after
  `offsets.retention.minutes`, and a re-created broker drops them all).
- **`DATA-75`.** A Parquet file whose first row group is over the 64 MiB
  preview bound is uploaded, and the Check step then says "This file has no
  columns." and Next stays off. The file cannot be loaded at all.

## Causes (verified at `6ea222fb6`)

- `dagster/dispar_orchestrate/ingest_factory.py::run_kafka_stream_batch`
  builds the consumer with `auto_offset_reset="earliest"` and subscribes. The
  platform's own record (`bronze_catalog.record_ingest_offset`,
  `lake.bronze_meta.ingest_offset`) is written after every batch, but its
  reader `last_committed_offset` is called by no product code. So a lost
  group offset means a silent full re-read, appended.
- `rust/crates/lakehouse-api/src/routes/uploads.rs::parquet_preview`: over the
  bound, the text is `parquet_header(&info)`, the header record alone. `cut`
  is then true because `info.rows > PARQUET_PREVIEW_ROWS`, and
  `upload_parse::preview` drops the last record of a cut head: the header.
  Two facts share one flag: "the text ends mid-record" and "the file holds
  more rows than shown". The same flag also drops one good row from every
  complete text of a file over 2,000 rows.

## Decisions (planner, made; the developer does not change them)

1. **The broker's offset wins; the platform's record is the fallback.** Before
   the subscribe, for every partition of the topic where
   `consumer.committed(tp)` is `None` and a matching record exists, the run
   commits `recorded + 1` to the group (`committed_offset` is the last offset
   LOADED, so the next one is `+ 1`), then subscribes and reads as today. No
   rebalance listener: kafka-python swallows a listener's exception. A commit
   while unsubscribed is made without a generation, which an empty group
   accepts.
2. **A record matches only the same group and the same topic.**
   `_INGEST_OFFSET_SCHEMA` gains `group_id String` and `topic_id String` at
   the end, through `additive_columns` (the existing mechanism; no new
   `ALTER` helper). `record_ingest_offset` writes both.
   - Another `group_id`: no resume. Changing the group ID is the one way a
     user has to read a topic again on purpose, and it keeps working.
   - Another `topic_id`: no resume. The topic was deleted and made again; its
     offsets mean other messages. The ID comes from kafka-python's cluster
     metadata (`consumer._client.cluster.topic_id(topic)`); it is a private
     path, so read it in ONE small helper that returns `""` when the broker
     or the library gives none, with a comment saying why.
   - An empty stored value (a row written before this change, or a broker
     without topic IDs) matches: not resuming would double the table.
3. **Fail closed when the record cannot be read.** When some partition has no
   group offset and ClickHouse does not answer, the run fails with a
   classified, retried failure and loads nothing. It must not fall back to
   the start of the topic. Only "the table does not exist" and "no row" mean
   a first run. A table from before the new columns must also be readable:
   run `_assert_or_create_all` for the schema before the read (it creates the
   table or adds the columns), so "table missing" needs no error sniffing.
   Pick the class from `ingest_errors.py` that is true of "the product's own
   store did not answer" and is in `RETRIED_CLASSES`; if none is true, stop
   and report. `test_last_committed_offset_returns_none_when_the_query_fails`
   encodes the old contract; replace it and say why in the commit.
   - *Amended 2026-12-14 after the developer's stop:* no class was true, so
     `api_unreachable` is widened, not a new class added (no migration; the
     class already means "our side, transient, retried"). Its phrase becomes
     "One of the product's own services could not be reached" wherever it is
     shown (`ingest_errors.CLASS_PHRASES`, `connector-ingest-panel.tsx`) or
     described (`connector_run.rs` doc comment, `connector-operations.md`
     row 2). The run raises a new typed exception with a fixed message,
     classified in `_classify_one` beside `ApiUnreachable`. It wraps only
     "did not answer" (connection error, timeout, 5xx); a schema drift or a
     refused query keeps its own class.
4. **`auto_offset_reset="earliest"` stays**, for a real first run and for a
   position the topic no longer holds.
5. **The broker checks stay in force.** `partitions_for_topic`, `committed`
   and the new commit dial the brokers BEFORE `consume_one_batch`, so they
   run under the same advertised-broker check and checking resolver it uses
   (`adapters/kafka.py`). An SSRF refusal there is recorded `rejected`, as
   today. Any other failure is recorded `failed` once, through the existing
   `except` paths: the new step goes inside the `try`. The consumer is closed
   on every path.
6. **A run that resumed from the record says so in its log**, with the
   partitions and positions (numbers only, no broker address).
7. **Preview: parse with "the text is cut" alone.** `preview` and
   `sample_records` get `cut_text`; `truncated` is then also true when
   `info.rows` is more than the rows shown. `upload_parse` is not changed.
8. **The bound stays 64 MiB** (`SEC-22` P1). Such a file shows its columns
   with the types it declares and no rows, and can be loaded.
9. **The page says what is true with no rows shown.** With `parquet.rows > 0`
   and no rows, the grid's line reads: "No rows to preview: the file's first
   row group is too big to read here. All N rows are loaded." With a sample
   of 0 rows the columns line reads "Types read from the file. Change a name
   or a type before loading." for Parquet, and the panel does not claim "All
   0 sampled rows fit these types." but "No rows were checked here. The load
   checks every value."

## Tasks (one commit each, in this order)

1. **`DATA-75` API.** `parquet_preview` per 7. Tests in
   `tests/upload_routes.rs`: a file of more than 2,000 rows whose first group
   is over the bound (`with_parquet_limits`, or a big enough file if the
   stack gives no hook) previews its columns, no rows, `truncated: true`, one
   `columnSpecs` entry per column with the declared type, and its ingest
   request is accepted; a complete text of a group with few rows in a file of
   more than 2,000 rows keeps its last row. Both must fail on the old code.
2. **`DATA-75` console.** Decision 9, with tests beside the existing ones
   (`upload-file-page.test.tsx`): the three sentences, and Next is enabled.
3. **`SRC-58` record.** Decisions 2 and 3 in `bronze_catalog.py`, tests in
   `test_bronze_catalog.py`.
4. **`SRC-58` resume.** Decisions 1, 4, 5, 6 in `ingest_factory.py` (and
   `adapters/kafka.py` if the broker check needs sharing). Tests: lost offset
   resumes at `recorded + 1`; an existing group offset is untouched and the
   record is not read; a first run starts at the beginning; another group;
   another topic ID; only the partition that lost its offset is set; the
   record unreadable fails and consumes nothing; an SSRF refusal in the new
   step is `rejected`. Correct the docstrings that say what the record does.
5. **`SRC-58` gate.** `ops/g6/g6_ingest_matrix_test.py`: after the Kafka
   reload, delete the group's offsets (`KafkaAdminClient`), run again, and
   the table has only the uncommitted messages more. Not runnable locally
   without the full profile: mark it *not verified* locally; CI runs g6.
6. **Docs.** `docs/core/features/upload-big-files-and-more-formats.md` (what
   a preview shows over the bound) and `connectors-that-work.md` (what a
   Kafka connector does when the group's position is lost, and that a new
   group ID reads the topic again). Then the Handoff below.

## Out of scope

Deduplicating Bronze appends (at-least-once stays); repairing rows already
doubled; a bigger preview bound; the "timeout" class of a closed port.

## Acceptance

`LH-DATA-17-01`: ten Parquet files with default row groups (first group over
64 MiB, about 2 GB in all) go through Check and load; the count matches.
`LH-SRC-6-43`: wrong port, recover, and the table gains no row; then again
with the group's offsets deleted at the broker.

## Handoff

### Slice 1 (DATA-75 done, SRC-58 tasks 3 done; tasks 4, 5 and the Kafka part of 6 NOT done)

Commits on `fix/src-58-data-75-kafka-position-parquet-preview` (PR #849):

- `aa76da69d` task 1, `DATA-75` API (committed by the coordinator from my working tree).
- `520ad869a` task 2, `DATA-75` console (same).
- `11bda7a7d` task 3, `SRC-58` record (`bronze_catalog.py`, `test_bronze_catalog.py`).
- `3ca50abc8` the `parquet_preview` comment cites `DATA-75` only.
- The upload doc (task 6, first half) was committed by the coordinator.

**STOP on task 4 (plan against the code).** Decision 3 asks for a class in
`RETRIED_CLASSES` that is true of "the product's own store (ClickHouse) did
not answer". None is: `api_unreachable` is shown to the user as "The product's
own API could not be reached" (`CLASS_PHRASES`, `connector-ingest-panel.tsx`),
`unreachable`/`timeout`/`source_busy` say "the source" (the Kafka broker, here),
`rate_limited` is a vendor. The class list is closed and shared with
migrations (`0072`, `0097`, `0165`), `connector_run.rs` and `connectors.ts`, so a
new class is a migration plus Rust and TypeScript, which is the planner's call,
not mine. Options: (a) widen the phrase of `api_unreachable` to "the product's
own services (API or store)"; (b) a new retried class. Tasks 4 and 5 and the
Kafka paragraph of `connectors-that-work.md` wait for that decision. Nothing of
them was started in the code.

Verified in kafka-python (installed source, 3.x, `~/.cache/rantai-dagster-venv`),
for when task 4 resumes:
- `committed(tp)` returns `None` only for "no offset" (broker offset `-1`) or an
  unknown topic in the group's offsets (a logged warning). Every other
  fetch error is raised (`consumer/group.py:700`, `coordinator/consumer.py:1136-1165`),
  so `None` is not a swallowed error.
- `commit()` while not subscribed uses `NO_GENERATION` (no `partitions_auto_assigned`)
  and raises on every broker error (`commit_offsets_sync`, `_handle_offset_commit_response`);
  a group with live members would answer unknown-member or illegal-generation
  (raised as `CommitFailedError`).
- `partitions_for_topic` returns an empty set for an unknown topic, so "topic
  missing" and "no partitions" look the same; the metadata fetch itself raises
  on a failed request. `cluster.topic_id(name)` returns a UUID or `None` (needs
  a broker with metadata v10+).
- The existing `_FakeStreamConsumer` in `test_ingest_factory.py` has only `.commit`; task 4 must give it
  `partitions_for_topic`, `committed` and `_client.cluster` (`brokers()`, `topic_id()`).

Commands run (all from `/home/hv/lakehouse-src58`):

- Rust: NOT run locally (owner's rule: no cargo here), to be verified by CI on PR #849. `rustfmt --edition 2024 --check` on `routes/uploads.rs` and `tests/upload_routes.rs`: clean. The two new Rust tests (`a_parquet_file_whose_first_row_group_is_over_the_bound_previews_its_columns_and_can_be_loaded`, `a_complete_parquet_text_of_a_file_over_two_thousand_rows_keeps_its_last_row`) were NOT proven to fail on the old code (a first cargo build was started before the rule and killed before it ran any test); reasoning only: the old code passed `cut = true` for any file over 2,000 rows, so the first lost the header and the second lost its tenth row.
- `bun test src/features/connectors/upload-file-page.test.tsx`: 101 pass, 0 fail. The new test fails on the old console code (stashed the two `.tsx` source changes, `-t "first row group is too big"`: 0 pass, 1 fail).
- `bun run typecheck`: no errors. `bun run lint`: 0 errors, 14 warnings (none in the files touched; the warning list is `src/services/http.ts` and others).
- `~/.cache/rantai-dagster-venv/bin/python -m pytest dispar_orchestrate/test_bronze_catalog.py -q`: 21 passed. With the old `bronze_catalog.py` (stashed): 9 failed, 12 passed, so the new tests fail on the old code.
- `python -m pytest dispar_orchestrate -q` (full): 2953 passed, 1 skipped, 1 failed: `test_code_server_guard.py::test_a_sigterm_reaches_the_code_server_and_the_guard_exits_zero` (child exit code 0, not SIGTERM). Not touched by this work; the machine was swapping during the run, so I take it as a timing failure, but I did not re-run it on `main`: *not verified*.
- `python3 ops/lint/check_intra_package_imports.py` and `check_bare_iceberg_count.py`: both OK.
- Not run: `docker compose` checks (no compose change), `ops/g6` (task 5 not written).

Deviations: none from the decisions made. Doubts: (1) the class above; (2) the `ReplacingMergeTree` key excludes `group_id`, so a record of a group that was changed is overwritten by the new group's first commit and going back to the old group ID does not resume (acceptable per decision 2, say so in the Kafka doc); (3) `truncated` for Parquet now compares `info.rows` with the rows shown (at most 20), so it is true for any Parquet file over 20 rows, as before.

## Review
