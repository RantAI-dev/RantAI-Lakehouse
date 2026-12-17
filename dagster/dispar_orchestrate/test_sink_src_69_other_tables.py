"""`SRC-69` (QA `LH-SRC-10-51`): a run of one connector's Bronze table must not empty
another connector's Bronze table.

The cause, read in `dlt` 1.30.0 and reproduced here. Every Bronze pipeline writes to
the one dataset `bronze`, so every pipeline's stored schemas sit in the one
`_dlt_version` folder, and a SQL source gives all of them the same schema name
(`sql_database`). A pipeline with no local copy (a recreated container) restores its
schema in `Pipeline._sync_destination` through `_get_stored_schema_by_hash_or_newest`,
which takes the NEWEST stored schema of that name in the whole dataset, whichever
pipeline wrote it. A `replace` run then reaches `Extract._handle_empty_tables`, which
writes an empty items file for every table of the schema that records the running
resource's name and got no data in this run. Both connectors read a source object of
the same name, so the other connector's table is truncated.

The harness is `test_load_modes_measurement.py`'s: `load_via_sink` itself, a local
Iceberg catalog, a SQLite source. No network, no query engine.
"""

from __future__ import annotations

import sqlite3
from pathlib import Path
from typing import Any

import pytest
from dlt.sources.sql_database import sql_database

from dispar_orchestrate.adapters.sink import LoadPlan, load_via_sink
from dispar_orchestrate.test_load_modes_measurement import (  # noqa: F401 -- `lab` and `items_db` are fixtures
    Lab,
    items_db,
    lab,
)

# Runs a real dlt pipeline against a local Iceberg table (registered in pyproject.toml);
# CI runs these in `dagster-loader-tests`, the rest in `dagster-unit-tests`.
pytestmark = pytest.mark.loader


def _items(tmp_path: Path) -> Any:
    """A fresh read of the SQLite `items` table, with no cursor: the same resource name
    (`items`) for every Bronze table loaded from it, as two connectors that both read a
    source object called `qa_orders` have."""
    return sql_database(
        credentials={"drivername": "sqlite", "database": str(tmp_path / "source.db")}, table_names=["items"]
    )


def test_src_69_a_replace_of_one_bronze_table_never_empties_another_tables_with_the_same_resource_name(
    lab: Lab, items_db: sqlite3.Connection, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """`SRC-69 (QA LH-SRC-10-51)`. Why this fails on the code before the fix, step by step:

    1. `t_one` is loaded: its pipeline (`bronze_ingest_t_one`) stores the schema
       `sql_database` holding `t_one`.
    2. `t_two` is loaded by ITS pipeline, which starts with no schema (it restores the state
       of `bronze_ingest_t_two`, there is none), so it stores `sql_database` holding only
       `t_two`. That file is now the newest `sql_database` in the dataset.
    3. The local copy of the pipelines is lost (`DLT_DATA_DIR` points to an empty directory,
       as in a recreated container). `load_via_sink` for `t_one` syncs from the bucket: the
       state of `bronze_ingest_t_one` is found and replaces the local one, so `dlt` downloads
       the schema `sql_database` by NAME, and gets the newest, the one of step 2, which holds
       `t_two` and not `t_one`.
    4. The `replace` run of `t_one` extracts the resource `items` into `t_one`. In
       `_handle_empty_tables`, `t_two` (a table that saw data, of the resource `items`) got no
       items, so an empty items file is written for it and the load truncates it.

    After the fix the pipeline of `t_one` holds no table but its own before it runs, so step 4
    finds nothing to truncate.
    """
    load_via_sink(_items(tmp_path), "t_one", lab.config, LoadPlan(mode="replace"))
    load_via_sink(_items(tmp_path), "t_two", lab.config, LoadPlan(mode="replace"))
    assert len(lab.rows("t_one")) == 3, "the setup: t_one holds the three rows"
    assert len(lab.rows("t_two")) == 3, "the setup: t_two holds the three rows"

    monkeypatch.setenv("DLT_DATA_DIR", str(tmp_path / "dlt-recreated-container"))
    result = load_via_sink(_items(tmp_path), "t_one", lab.config, LoadPlan(mode="replace"))

    assert not result.has_failed_jobs
    assert len(lab.rows("t_one")) == 3, "t_one is replaced with the three rows it was read from"
    assert len(lab.rows("t_two")) == 3, "t_two, another table's, is not touched by t_one's run"
