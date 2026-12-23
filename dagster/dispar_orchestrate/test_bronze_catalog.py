"""Unit tests for `dagster/dispar_orchestrate/bronze_catalog.py`'s
`record_ingest_run` (WS3 plan review Z9) and its `register_bronze_table`
slug guard (DATA-40 D2).

Mirrors `test_capacity_snapshot.py::test_record_capacity_snapshot_writes_one_row`'s
monkeypatch shape: `record_ingest_run` is defined IN `bronze_catalog`, so
`_ch_exec`/`_assert_or_create_all` are patched directly on the
`bronze_catalog` module object, not on some importer of it.

Run with:
`~/.cache/rantai-dagster-venv/bin/python -m pytest dagster/dispar_orchestrate/test_bronze_catalog.py -q`
"""

from __future__ import annotations

import pytest
import requests

from dispar_orchestrate import bronze_catalog
from dispar_orchestrate.bronze_catalog import (
    ClickHouseTarget,
    SlugConflictError,
    last_committed_offset,
    record_ingest_offset,
    record_ingest_run,
    register_bronze_table,
)


def test_record_ingest_run_creates_the_table_and_inserts_a_row(monkeypatch):
    executed = []
    monkeypatch.setattr(bronze_catalog, "_ch_query_json", lambda target, stmt: [])
    monkeypatch.setattr(bronze_catalog, "_ch_exec", lambda target, stmt: executed.append(stmt))
    record_ingest_run(
        connector_id="conn-x",
        job="ingest_job",
        object_name="orders",
        rows=42,
        started_at="2026-09-11T00:00:00Z",
        ended_at="2026-09-11T00:00:05Z",
        status="succeeded",
        target=ClickHouseTarget(url="http://ch", user="default", password=""),
    )
    assert any("CREATE TABLE IF NOT EXISTS lake.`bronze_meta.ingest_run`" in s for s in executed)
    assert any("INSERT INTO lake.`bronze_meta.ingest_run`" in s and "'conn-x'" in s for s in executed)


def test_record_ingest_run_writes_null_rows_when_the_count_is_unmeasured(monkeypatch):
    # WS3 plan review Z9: rows=None (never a fabricated 0) renders as
    # SQL NULL, not the string "None" or the integer 0.
    executed = []
    monkeypatch.setattr(bronze_catalog, "_ch_query_json", lambda target, stmt: [])
    monkeypatch.setattr(bronze_catalog, "_ch_exec", lambda target, stmt: executed.append(stmt))
    record_ingest_run(
        connector_id="conn-x",
        job="ingest_job",
        object_name="orders",
        rows=None,
        started_at="2026-09-11T00:00:00Z",
        ended_at="2026-09-11T00:00:05Z",
        status="rejected",
        error="ssrf blocked",
        target=ClickHouseTarget(url="http://ch", user="default", password=""),
    )
    insert = next(s for s in executed if "INSERT INTO" in s)
    assert ", NULL, " in insert


def test_record_ingest_run_defaults_error_to_empty_string(monkeypatch):
    executed = []
    monkeypatch.setattr(bronze_catalog, "_ch_query_json", lambda target, stmt: [])
    monkeypatch.setattr(bronze_catalog, "_ch_exec", lambda target, stmt: executed.append(stmt))
    record_ingest_run(
        connector_id="conn-x",
        job="ingest_job",
        object_name="orders",
        rows=1,
        started_at="2026-09-11T00:00:00Z",
        ended_at="2026-09-11T00:00:05Z",
        status="succeeded",
        target=ClickHouseTarget(url="http://ch", user="default", password=""),
    )
    insert = next(s for s in executed if "INSERT INTO" in s)
    assert insert.rstrip().endswith("'')")


# ── record_ingest_offset / last_committed_offset ─────────────────────────


def test_record_ingest_offset_creates_the_table_and_inserts_a_row(monkeypatch):
    executed = []
    monkeypatch.setattr(bronze_catalog, "_ch_query_json", lambda target, stmt: [])
    monkeypatch.setattr(bronze_catalog, "_ch_exec", lambda target, stmt: executed.append(stmt))
    record_ingest_offset(
        "conn-kafka",
        "orders",
        0,
        11,
        target=ClickHouseTarget(url="http://ch", user="default", password=""),
    )
    assert any("CREATE TABLE IF NOT EXISTS lake.`bronze_meta.ingest_offset`" in s for s in executed)
    insert = next(s for s in executed if "INSERT INTO lake.`bronze_meta.ingest_offset`" in s)
    assert "'conn-kafka'" in insert
    assert "'orders'" in insert
    assert ", 0, 11, " in insert  # partition_id, committed_offset -- integers, not quoted


_CH = ClickHouseTarget(url="http://ch", user="default", password="")


def _offset_store(monkeypatch, rows, *, table_exists=True):
    """A ClickHouse that holds `rows` for the offset read and nothing else.
    Returns what was executed. `table_exists=False` makes the schema step
    create the table, as on a connector's first run."""
    executed: list[str] = []

    def query(target, stmt):
        if "FROM system.tables" in stmt:
            return [{"engine": "ReplacingMergeTree", "sorting_key": "connector_id, topic, partition_id"}] if table_exists else []
        if "FROM system.columns" in stmt:
            return [{"name": name, "type": ty} for name, ty in bronze_catalog._INGEST_OFFSET_SCHEMA.columns]
        executed.append(stmt)
        return rows

    monkeypatch.setattr(bronze_catalog, "_ch_query_json", query)
    monkeypatch.setattr(bronze_catalog, "_ch_exec", lambda target, stmt: executed.append(stmt))
    return executed


def test_record_ingest_offset_writes_the_group_and_the_topic_id(monkeypatch):
    # SRC-58: the record says which group and which incarnation of the topic it is for.
    executed = []
    monkeypatch.setattr(bronze_catalog, "_ch_query_json", lambda target, stmt: [])
    monkeypatch.setattr(bronze_catalog, "_ch_exec", lambda target, stmt: executed.append(stmt))
    record_ingest_offset("conn-kafka", "orders", 0, 11, group_id="grp-a", topic_id="tid-1", target=_CH)
    insert = next(s for s in executed if "INSERT INTO lake.`bronze_meta.ingest_offset`" in s)
    assert "group_id, topic_id) VALUES" in insert
    assert insert.rstrip().endswith("'grp-a', 'tid-1')")


def test_the_offset_table_gets_the_two_new_columns_through_the_additive_path(monkeypatch):
    # SRC-58: a table created before the two columns existed keeps its rows and is ALTERed.
    executed = []
    old_columns = bronze_catalog._INGEST_OFFSET_SCHEMA.columns[:-2]
    state = {"columns": old_columns}

    def query(target, stmt):
        if "FROM system.tables" in stmt:
            return [{"engine": "ReplacingMergeTree", "sorting_key": "connector_id, topic, partition_id"}]
        if "FROM system.columns" in stmt:
            return [{"name": name, "type": ty} for name, ty in state["columns"]]
        return []

    def run(target, stmt):
        executed.append(stmt)
        if stmt.startswith("ALTER TABLE"):
            state["columns"] = bronze_catalog._INGEST_OFFSET_SCHEMA.columns

    monkeypatch.setattr(bronze_catalog, "_ch_query_json", query)
    monkeypatch.setattr(bronze_catalog, "_ch_exec", run)
    record_ingest_offset("conn-kafka", "orders", 0, 11, group_id="g", target=_CH)
    alters = [s for s in executed if s.startswith("ALTER TABLE")]
    assert any("group_id String" in s for s in alters)
    assert any("topic_id String" in s for s in alters)


def test_last_committed_offset_returns_none_when_nothing_was_ever_committed(monkeypatch):
    _offset_store(monkeypatch, [])
    assert last_committed_offset(_CH, "conn-kafka", "orders", 0, group_id="g") is None


def test_last_committed_offset_on_a_first_run_creates_the_table_and_returns_none(monkeypatch):
    # SRC-58: "the table does not exist" is a first run, found by the schema step and not by
    # sniffing an error from the query.
    executed = _offset_store(monkeypatch, [], table_exists=False)
    assert last_committed_offset(_CH, "conn-kafka", "orders", 0, group_id="g") is None
    assert any("CREATE TABLE IF NOT EXISTS lake.`bronze_meta.ingest_offset`" in s for s in executed)


def test_last_committed_offset_does_not_hide_a_failed_read_as_a_first_run(monkeypatch):
    # SRC-58 (replaces `..._returns_none_when_the_query_fails`): the old contract turned "ClickHouse
    # did not answer" into None, and the caller read the whole topic again. Now the failure
    # reaches the caller, which fails the run and loads nothing.
    import requests

    def _raise(target, stmt):
        raise requests.ConnectionError("unreachable")

    monkeypatch.setattr(bronze_catalog, "_ch_query_json", _raise)
    monkeypatch.setattr(bronze_catalog, "_ch_exec", lambda target, stmt: None)
    with pytest.raises(requests.ConnectionError):
        last_committed_offset(_CH, "conn-kafka", "orders", 0, group_id="g")


def test_last_committed_offset_returns_the_real_committed_value(monkeypatch):
    _offset_store(monkeypatch, [{"committed_offset": "11", "group_id": "g", "topic_id": "t1"}])
    assert last_committed_offset(_CH, "conn-kafka", "orders", 0, group_id="g", topic_id="t1") == 11


def test_last_committed_offset_does_not_resume_another_group(monkeypatch):
    # SRC-58 decision 2: changing the group ID is how a user reads a topic again on purpose.
    _offset_store(monkeypatch, [{"committed_offset": "11", "group_id": "old-group", "topic_id": "t1"}])
    assert last_committed_offset(_CH, "conn-kafka", "orders", 0, group_id="new-group", topic_id="t1") is None


def test_last_committed_offset_does_not_resume_a_topic_that_was_made_again(monkeypatch):
    _offset_store(monkeypatch, [{"committed_offset": "11", "group_id": "g", "topic_id": "t1"}])
    assert last_committed_offset(_CH, "conn-kafka", "orders", 0, group_id="g", topic_id="t2") is None


def test_last_committed_offset_matches_when_a_stored_or_a_current_id_is_unknown(monkeypatch):
    # A row written before SRC-58 has neither id; a broker without topic IDs gives none. Both match,
    # because not resuming would double the table.
    _offset_store(monkeypatch, [{"committed_offset": "11", "group_id": "", "topic_id": ""}])
    assert last_committed_offset(_CH, "conn-kafka", "orders", 0, group_id="g", topic_id="t2") == 11
    _offset_store(monkeypatch, [{"committed_offset": "12", "group_id": "g", "topic_id": "t1"}])
    assert last_committed_offset(_CH, "conn-kafka", "orders", 0, group_id="g", topic_id="") == 12


# ── DATA-40 D2: the slug guard on the write side ─────────────────────────
#
# The catalog reads two registries (`lake.bronze_meta.*` and
# `lake.bronze_meta_sec.*`); one slug must name one dataset (D1). The
# writer therefore refuses a slug the SECONDARY registry holds, and it
# refuses it BEFORE the first insert (D2), so a refused write leaves the
# primary registry untouched.
#
# The fake below is the module's own fake-ClickHouse shape: the registry
# tables do not exist yet (the R10 schema bootstrap creates them, which is
# why `_ch_query_json` answers the `system.tables` read with no rows), and
# the secondary registry holds exactly the slugs the test gives it.


def _fake_clickhouse(monkeypatch, *, secondary_slugs):
    """A fake ClickHouse whose secondary registry holds `secondary_slugs`.

    Returns the statements that were executed and the statements that were
    read, so a test can assert both what was written and what was asked.
    """
    executed: list[str] = []
    queries: list[str] = []

    def _query_json(target, stmt):
        queries.append(stmt)
        if "FROM lake.`bronze_meta_sec.dataset_catalog`" not in stmt:
            # The R10 schema bootstrap's `system.tables` read: the registry
            # tables do not exist yet, so they are created.
            return []
        return [{"slug": slug} for slug in secondary_slugs if f"'{slug}'" in stmt]

    monkeypatch.setattr(bronze_catalog, "_ch_query_json", _query_json)
    monkeypatch.setattr(bronze_catalog, "_ch_exec", lambda target, stmt: executed.append(stmt))
    return executed, queries


def test_register_bronze_table_refuses_a_slug_the_secondary_registry_holds(monkeypatch):
    executed, _queries = _fake_clickhouse(monkeypatch, secondary_slugs=["orders"])

    with pytest.raises(SlugConflictError) as err:
        register_bronze_table(
            slug="orders",
            title="Orders",
            description="The orders",
            bronze_table_name="orders_raw",
            row_count=10,
            target=ClickHouseTarget(url="http://ch", user="default", password=""),
        )

    assert "orders" in str(err.value)
    assert not [s for s in executed if "INSERT INTO" in s], (
        "a refused slug inserts nothing: " + repr(executed)
    )


def test_register_bronze_table_registers_a_free_slug_as_before(monkeypatch):
    executed, _queries = _fake_clickhouse(monkeypatch, secondary_slugs=["returns"])

    register_bronze_table(
        slug="orders",
        title="Orders",
        description="The orders",
        bronze_table_name="orders_raw",
        row_count=10,
        columns=[("id", "UInt64", "The id")],
        target=ClickHouseTarget(url="http://ch", user="default", password=""),
    )

    inserts = [s for s in executed if "INSERT INTO" in s]
    assert len(inserts) == 3, f"catalog, sync and column rows are written: {executed!r}"
    assert all("'orders'" in s for s in inserts), inserts
    assert any("lake.`bronze_meta.dataset_catalog`" in s for s in inserts), inserts


def test_the_slug_in_the_conflict_check_is_a_bound_literal(monkeypatch):
    # A slug with a quote in it: interpolated raw it would break the
    # statement, so it has to go through `_sql_string_literal`.
    _executed, queries = _fake_clickhouse(monkeypatch, secondary_slugs=[])

    register_bronze_table(
        slug="or'ders",
        title="Orders",
        description="The orders",
        bronze_table_name="orders_raw",
        row_count=10,
        target=ClickHouseTarget(url="http://ch", user="default", password=""),
    )

    check = next(q for q in queries if "FROM lake.`bronze_meta_sec.dataset_catalog`" in q)
    assert "FINAL" in check, check
    assert "WHERE slug = 'or\\'ders'" in check, check
    assert "or'ders" not in check.replace("or\\'ders", ""), check


# ── The additive column on an EXISTING table (OPS-8) ───────────────────
#
# `lake.bronze_meta.storage_layer_snapshot` was created by the daily job
# itself, with the seven columns it had before the job measured the bytes
# stored on disk. A deployment that already ran the job holds it WITHOUT
# the eighth column, and the R10 guard demands the EXACT column tuple -- so
# the column is ADDED with `ALTER TABLE ... ADD COLUMN IF NOT EXISTS`:
# the rows stay, the column is appended last, and the table is never
# dropped. Dropping it would throw away every measurement ever taken.


_OLD_STORAGE_LAYER_COLUMNS = [
    {"name": "day", "type": "Date"},
    {"name": "layer", "type": "String"},
    {"name": "table_count", "type": "UInt32"},
    {"name": "total_bytes", "type": "UInt64"},
    {"name": "tables_skipped", "type": "UInt32"},
    {"name": "skipped_reason", "type": "String"},
    {"name": "measured_at", "type": "DateTime64(3, 'UTC')"},
]


def _fake_clickhouse_with_existing_table(monkeypatch, columns):
    """A ClickHouse that already holds the storage table with `columns`.

    The `ADD COLUMN` the schema path issues really adds the column to the
    fake's column list, so the read-back the schema path does sees what
    the server would hold after the ALTER."""
    executed: list[str] = []

    def _query_json(_target, stmt):
        if "FROM system.tables" in stmt:
            return [{"engine": "ReplacingMergeTree", "sorting_key": "layer, day"}]
        if "FROM system.columns" in stmt:
            return list(columns)
        raise AssertionError(f"unexpected query: {stmt}")

    def _exec(_target, stmt):
        executed.append(stmt)
        if "ADD COLUMN" in stmt:
            columns.append({"name": "stored_bytes", "type": "Nullable(UInt64)"})

    monkeypatch.setattr(bronze_catalog, "_ch_query_json", _query_json)
    monkeypatch.setattr(bronze_catalog, "_ch_exec", _exec)
    return executed


def _storage_layer_row():
    return bronze_catalog.StorageLayerRow(
        layer="bronze",
        table_count=2,
        total_bytes=350,
        tables_skipped=0,
        skipped_reason="",
        stored_bytes=580,
    )


def test_an_existing_table_gets_the_new_column_without_losing_its_rows(monkeypatch):
    """The table already exists with the seven columns it had before: the
    column is ADDED with `ALTER TABLE ... ADD COLUMN IF NOT EXISTS`, the
    rows stay, the column lands last (where the canonical shape puts it,
    so the exact comparison matches again), and no `SchemaDriftError` is
    raised."""
    columns = list(_OLD_STORAGE_LAYER_COLUMNS)
    executed = _fake_clickhouse_with_existing_table(monkeypatch, columns)

    bronze_catalog.record_storage_layer_snapshot(
        day="2026-11-18",
        rows=[_storage_layer_row()],
        target=ClickHouseTarget(url="http://ch", user="default", password=""),
    )

    alters = [s for s in executed if "ALTER TABLE" in s]
    assert len(alters) == 1, executed
    assert alters[0] == (
        "ALTER TABLE lake.`bronze_meta.storage_layer_snapshot` "
        "ADD COLUMN IF NOT EXISTS stored_bytes Nullable(UInt64)"
    ), alters
    assert not [s for s in executed if "DROP" in s.upper()], executed
    assert columns[-1] == {"name": "stored_bytes", "type": "Nullable(UInt64)"}, columns
    inserts = [s for s in executed if "INSERT INTO" in s]
    assert len(inserts) == 1, executed
    assert "stored_bytes" in inserts[0], inserts


def test_the_additive_column_is_added_only_once_and_a_table_that_has_it_is_left_alone(
    monkeypatch,
):
    """`IF NOT EXISTS` makes the statement idempotent: a table that already
    holds the column is not altered again, and the write still goes
    through."""
    columns = list(_OLD_STORAGE_LAYER_COLUMNS)
    columns.append({"name": "stored_bytes", "type": "Nullable(UInt64)"})
    executed = _fake_clickhouse_with_existing_table(monkeypatch, columns)

    bronze_catalog.record_storage_layer_snapshot(
        day="2026-11-18",
        rows=[_storage_layer_row()],
        target=ClickHouseTarget(url="http://ch", user="default", password=""),
    )

    assert not [s for s in executed if "ALTER TABLE" in s], executed
    assert len([s for s in executed if "INSERT INTO" in s]) == 1, executed


def test_a_stored_bytes_column_of_another_type_is_drift_and_is_not_rewritten(monkeypatch):
    """A column the table holds under the right NAME but with another TYPE
    is drift: the `ADD` never runs for it (the column is not missing), and
    the exact comparison raises `SchemaDriftError` rather than leaving a
    silently wrong column behind."""
    columns = list(_OLD_STORAGE_LAYER_COLUMNS)
    columns.append({"name": "stored_bytes", "type": "UInt64"})
    executed = _fake_clickhouse_with_existing_table(monkeypatch, columns)

    with pytest.raises(bronze_catalog.SchemaDriftError):
        bronze_catalog.record_storage_layer_snapshot(
            day="2026-11-18",
            rows=[_storage_layer_row()],
            target=ClickHouseTarget(url="http://ch", user="default", password=""),
        )

    assert not [s for s in executed if "ALTER TABLE" in s], executed
    assert not [s for s in executed if "INSERT INTO" in s], executed


# ── BLD-26 (`LH-BLD-15-03` finding 1): ClickHouse HTTP error bodies ──────


def test_ch_exec_includes_clickhouse_error_body_and_redacts_secrets(monkeypatch):
    import requests

    class _FakeResponse:
        status_code = 500
        reason = "Internal Server Error"
        text = (
            "Code: 395. DB::Exception: Value passed to 'throwIf' function is non-zero: "
            "while executing 'FUNCTION throwIf(..., QA forced failure NR-016)' "
            "(url=http://admin:supersecret@ch:8123/?password=pw123&token=tok456 "
            "Authorization: Bearer top-secret-jwt)"
        )

        def raise_for_status(self):
            raise requests.HTTPError(
                "500 Server Error: Internal Server Error for url: http://admin:supersecret@ch:8123/",
                response=self,
            )

    monkeypatch.setattr(bronze_catalog.requests, "post", lambda *a, **kw: _FakeResponse())
    target = ClickHouseTarget(url="http://ch:8123", user="admin", password="supersecret")

    with pytest.raises(requests.HTTPError) as err:
        bronze_catalog._ch_exec(target, "SELECT throwIf(1, 'QA forced failure NR-016')")

    msg = str(err.value)
    assert "ClickHouse HTTP 500 Internal Server Error" in msg
    assert "QA forced failure NR-016" in msg
    assert "supersecret" not in msg
    assert "pw123" not in msg
    assert "tok456" not in msg
    assert "top-secret-jwt" not in msg


def test_query_json_includes_clickhouse_error_body_and_truncates_huge_messages(monkeypatch):
    import requests

    class _FakeResponse:
        status_code = 500
        reason = "Internal Server Error"
        text = "Code: 47. DB::Exception: " + ("x" * 3000)

        def raise_for_status(self):
            raise requests.HTTPError("500 Server Error", response=self)

    monkeypatch.setattr(bronze_catalog.requests, "post", lambda *a, **kw: _FakeResponse())
    target = ClickHouseTarget(url="http://ch:8123", user="default", password="secret")

    with pytest.raises(requests.HTTPError) as err:
        target.query_json("SELECT missing_col FROM bronze.orders")

    msg = str(err.value)
    assert "Code: 47. DB::Exception:" in msg
    assert msg.endswith("... (truncated)")
    assert len(msg) < 1700



# ── the folder file manifest (SRC-78) ────────────────────────────────────


def _manifest_store(monkeypatch, rows):
    """A ClickHouse that holds the manifest table and `rows` for the read."""
    executed: list[str] = []
    queries: list[str] = []
    schema = bronze_catalog._FILE_MANIFEST_SCHEMA

    def query(target, stmt):
        queries.append(stmt)
        if "FROM system.tables" in stmt:
            return [{"engine": schema.engine, "sorting_key": ", ".join(schema.order_by)}]
        if "FROM system.columns" in stmt:
            return [{"name": name, "type": ty} for name, ty in schema.columns]
        return rows

    monkeypatch.setattr(bronze_catalog, "_ch_query_json", query)
    monkeypatch.setattr(bronze_catalog, "_ch_exec", lambda target, stmt: executed.append(stmt))
    return executed, queries


def test_record_loaded_file_creates_the_table_and_inserts_an_escaped_row(monkeypatch):
    executed = []
    monkeypatch.setattr(bronze_catalog, "_ch_query_json", lambda target, stmt: [])
    monkeypatch.setattr(bronze_catalog, "_ch_exec", lambda target, stmt: executed.append(stmt))
    bronze_catalog.record_loaded_file(
        connector_id="conn-files",
        target_table="orders",
        file="sales/it's\\.csv",
        fingerprint="e1:16",
        size=16,
        rows=None,
        run_id="run-1",
        target=_CH,
    )
    assert any("CREATE TABLE IF NOT EXISTS lake.`bronze_meta.file_manifest`" in s for s in executed)
    insert = next(s for s in executed if s.startswith("INSERT"))
    assert "('conn-files', 'orders', 'sales/it\\'s\\\\.csv', 'e1:16', 16, NULL, 'run-1', " in insert


def test_loaded_files_reads_the_current_fingerprint_per_file_of_one_target(monkeypatch):
    _, queries = _manifest_store(monkeypatch, [{"file": "sales/a.csv", "fingerprint": "e1:16"}])
    assert bronze_catalog.loaded_files("conn-files", "orders", target=_CH) == {"sales/a.csv": "e1:16"}
    read = queries[-1]
    assert "FINAL" in read and "connector_id = 'conn-files'" in read and "target = 'orders'" in read


def test_loaded_files_does_not_turn_a_failed_read_into_nothing_loaded(monkeypatch):
    def fail(target, stmt):
        raise requests.ConnectionError("down")

    monkeypatch.setattr(bronze_catalog, "_ch_query_json", fail)
    monkeypatch.setattr(bronze_catalog, "_ch_exec", lambda target, stmt: None)
    with pytest.raises(requests.ConnectionError):
        bronze_catalog.loaded_files("conn-files", "orders", target=_CH)


def test_clear_file_manifest_deletes_one_connectors_target_only(monkeypatch):
    executed, _ = _manifest_store(monkeypatch, [])
    bronze_catalog.clear_file_manifest("conn-files", "orders", target=_CH)
    delete = next(s for s in executed if s.startswith("DELETE"))
    assert delete == (
        "DELETE FROM lake.`bronze_meta.file_manifest` WHERE connector_id = 'conn-files' AND target = 'orders'"
    )


def test_the_manifest_is_not_part_of_the_registry_schemas():
    assert bronze_catalog._FILE_MANIFEST_SCHEMA not in bronze_catalog.EXPECTED_SCHEMAS
