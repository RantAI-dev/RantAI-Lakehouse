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

## Review
