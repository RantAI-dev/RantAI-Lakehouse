"""`SRC-69` (QA `LH-SRC-10-51`): `sink._keep_only_own_table` leaves a Bronze pipeline holding
no data table but its own. Unit tests on real `dlt` schemas and a stand-in pipeline that
holds them, as `Pipeline.schemas` does; no network, no run. The loader test that shows the
effect on a load is `test_sink_src_69_other_tables.py`.
"""

from __future__ import annotations

import logging
from typing import Any

import dlt
import pytest

from dispar_orchestrate.adapters.sink import _keep_only_own_table


class _Pipeline:
    """The one thing the helper reads of a pipeline: `schemas`, a mapping of name to schema."""

    def __init__(self, *schemas: dlt.Schema) -> None:
        self.schemas = {schema.name: schema for schema in schemas}


def _schema(name: str, *tables: str, nested: tuple[tuple[str, str], ...] = ()) -> dlt.Schema:
    """A schema with the `dlt` tables every schema starts with, plus a data table for each
    of `tables` (read from the resource `items`) and each `(child, parent)` of `nested`."""
    schema = dlt.Schema(name)
    column: Any = {"id": {"name": "id", "data_type": "bigint"}}
    for table in tables:
        schema.update_table({"name": table, "columns": column, "resource": "items"})
    for child, parent in nested:
        schema.update_table({"name": child, "columns": column, "parent": parent})
    return schema


def _data_tables(schema: dlt.Schema) -> list[str]:
    return sorted(name for name in schema.tables if not name.startswith("_dlt_"))


def test_src_69_a_schema_that_holds_another_data_table_keeps_only_the_own_table_and_the_dlt_tables(
    caplog: pytest.LogCaptureFixture,
) -> None:
    """`SRC-69 (QA LH-SRC-10-51)`: the own table and `_dlt_*` stay, every other data table goes,
    and the removal is logged by name, once."""
    schema = _schema("sql_database", "t_one", "t_two", "t_three")
    dlt_tables = sorted(name for name in schema.tables if name.startswith("_dlt_"))
    assert dlt_tables, "the setup: a schema starts with `dlt`'s own tables"

    with caplog.at_level(logging.WARNING, logger="dispar_orchestrate.adapters.sink"):
        removed = _keep_only_own_table(_Pipeline(schema), "t_one")

    assert removed == ["t_three", "t_two"]
    assert _data_tables(schema) == ["t_one"]
    assert sorted(name for name in schema.tables if name.startswith("_dlt_")) == dlt_tables
    warnings = [record.getMessage() for record in caplog.records if "SRC-69" in record.getMessage()]
    assert len(warnings) == 1 and "t_two" in warnings[0] and "t_three" in warnings[0]


def test_src_69_every_schema_the_pipeline_holds_is_cleaned_and_the_own_tables_nested_tables_stay() -> None:
    """`SRC-69 (QA LH-SRC-10-51)`: a pipeline fed by more than one kind of source holds more than one
    schema (`_incremental_cursors`); each is cleaned. A table nested under the own table is part
    of it, and one nested under another table goes with its parent."""
    first = _schema("sql_database", "t_one", "t_two", nested=(("t_one__rows", "t_one"), ("t_two__rows", "t_two")))
    second = _schema("other_source", "t_two")

    removed = _keep_only_own_table(_Pipeline(first, second), "t_one")

    assert _data_tables(first) == ["t_one", "t_one__rows"]
    assert _data_tables(second) == []
    assert "t_two__rows" in removed and removed.count("t_two") == 2


def test_src_69_a_schema_that_holds_only_the_own_table_is_left_unchanged_with_no_warning(
    caplog: pytest.LogCaptureFixture,
) -> None:
    """`SRC-69 (QA LH-SRC-10-51)`: the normal case costs nothing and says nothing."""
    schema = _schema("sql_database", "t_one")
    before = schema.to_dict()

    with caplog.at_level(logging.WARNING, logger="dispar_orchestrate.adapters.sink"):
        removed = _keep_only_own_table(_Pipeline(schema), "t_one")

    assert removed == []
    assert schema.to_dict() == before
    assert not [record for record in caplog.records if "SRC-69" in record.getMessage()]


def test_src_69_a_pipeline_with_no_schema_yet_is_left_alone() -> None:
    """`SRC-69 (QA LH-SRC-10-51)`: a table's first run has nothing restored; the helper does nothing."""
    assert _keep_only_own_table(_Pipeline(), "t_one") == []
