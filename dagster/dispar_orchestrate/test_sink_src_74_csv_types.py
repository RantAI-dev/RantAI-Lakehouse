"""`SRC-74` (QA `LH-SRC-6-46` and `LH-SRC-6-51`): the typed cells of a CSV file reach Bronze
with the types the Table finder's preview shows, and a table made before that keeps the
types it has.

Three cases, through `load_via_sink` itself on a local Iceberg catalog (the harness of
`test_load_modes_measurement.py`; same limits: not Lakekeeper, no query engine):

- a NEW table made from a `qa_orders`-shaped file gets `bigint`, `double` and `date`;
- an EXISTING table whose columns are text (made when every cell was text) takes the same
  file, keeps its text columns, and keeps the file's own text (`007` stays `007`);
- an EXISTING typed table and a file with a value that does not fit stop the load before
  it writes (decision D5): the table is as it was.
"""

from __future__ import annotations

import csv
import io
from datetime import date

import pytest

from dispar_orchestrate.adapters import csv_types
from dispar_orchestrate.adapters.sink import LoadPlan, bronze_column_names, held_column_types, load_via_sink
from dispar_orchestrate.test_load_modes_measurement import Lab, lab  # noqa: F401 -- `lab` is a fixture

# Runs a real dlt pipeline against a local Iceberg table (registered in pyproject.toml);
# CI runs these in `dagster-loader-tests`, the rest in `dagster-unit-tests`.
pytestmark = pytest.mark.loader

ORDERS = "order_id,customer,amount,placed_on\n007,acme,10.50,2026-10-15\n2,beta,3,2026-10-16\n"


def _file(text: str) -> csv_types.CsvRows:
    return csv_types.CsvRows(lambda: csv.DictReader(io.StringIO(text)))


def _normalize(name: str) -> str:
    return bronze_column_names([name])[0]


def _types(lab: Lab, name: str) -> dict[str, str]:
    return {f.name: str(f.field_type) for f in lab.table(name).schema().fields if not f.name.startswith("_")}


def test_a_new_table_made_from_a_qa_orders_shaped_file_gets_bigint_double_and_date(lab: Lab) -> None:
    text = ORDERS.replace("007", "1")
    assert held_column_types("orders", lab.config) == {}, "the table does not exist yet"

    load_via_sink(_file(text), "orders", lab.config, LoadPlan(mode="replace"))

    assert _types(lab, "orders") == {
        "order_id": "long",
        "customer": "string",
        "amount": "double",
        "placed_on": "date",
    }
    first = {k: v for k, v in lab.rows("orders")[0].items() if not k.startswith("_")}
    assert first == {"order_id": 1, "customer": "acme", "amount": 10.5, "placed_on": date(2026, 10, 15)}


def test_an_existing_table_with_text_columns_takes_the_file_and_keeps_text(lab: Lab) -> None:
    # The table as the connector made it before this change: every cell text.
    old = [{"order_id": "1", "customer": "acme", "amount": "10.50", "placed_on": "2026-10-15"}]
    load_via_sink(old, "orders", lab.config, LoadPlan(mode="replace"))
    before = _types(lab, "orders")
    assert set(before.values()) == {"string"}, "the setup: every column is text"

    held = held_column_types("orders", lab.config)
    rows = _file(ORDERS).for_table(held, _normalize)
    load_via_sink(rows, "orders", lab.config, LoadPlan(mode="replace"))

    assert _types(lab, "orders") == before, "the load changed no column's type"
    assert {k: v for k, v in lab.rows("orders")[0].items() if not k.startswith("_")} == {
        "order_id": "007",
        "customer": "acme",
        "amount": "10.50",
        "placed_on": "2026-10-15",
    }
    assert len(lab.rows("orders")) == 2


def test_a_value_that_does_not_fit_a_typed_table_stops_the_load_and_leaves_the_table_as_it_was(lab: Lab) -> None:
    load_via_sink(_file("order_id,amount\n1,2.5\n2,3\n"), "orders", lab.config, LoadPlan(mode="replace"))
    before_types, before_rows = _types(lab, "orders"), lab.rows("orders")
    assert before_types == {"order_id": "long", "amount": "double"}

    held = held_column_types("orders", lab.config)
    with pytest.raises(csv_types.ColumnTypeMismatch) as failure:
        _file("order_id,amount\n1,2.5\n2.5,3\n").for_table(held, _normalize)

    assert failure.value.column == "order_id"
    assert "2.5" not in str(failure.value), "a cell's value is never in the message"
    assert _types(lab, "orders") == before_types
    assert lab.rows("orders") == before_rows
