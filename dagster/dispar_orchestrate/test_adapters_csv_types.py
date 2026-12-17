"""Tests for `adapters/csv_types.py` (`SRC-74`): a CSV file's columns load with the
types the Table finder's preview shows. No network, no files: rows are built in memory.
"""

from __future__ import annotations

import csv
import io
from datetime import date, datetime, timezone

from dispar_orchestrate import discover
from dispar_orchestrate.adapters import csv_types


def _rows(text: str) -> list[dict]:
    return list(csv.DictReader(io.StringIO(text)))


def test_the_preview_and_the_load_use_the_same_inference_function() -> None:
    assert discover.infer_text_type is csv_types.infer_text_type


def test_an_all_integer_column_loads_as_python_ints() -> None:
    typed = list(csv_types.typed_rows(_rows("order_id,note\n1,a\n22,b\n")))
    assert typed == [{"order_id": 1, "note": "a"}, {"order_id": 22, "note": "b"}]
    assert all(type(row["order_id"]) is int for row in typed)


def test_a_column_with_decimals_loads_as_python_floats() -> None:
    typed = list(csv_types.typed_rows(_rows("amount\n10\n2.5\n")))
    assert typed == [{"amount": 10.0}, {"amount": 2.5}]
    assert all(type(row["amount"]) is float for row in typed)


def test_a_blank_cell_of_a_typed_column_is_none() -> None:
    typed = list(csv_types.typed_rows(_rows("qty,due,ok\n1,2026-10-15,true\n,,\n  ,  ,  \n")))
    assert typed[1] == {"qty": None, "due": None, "ok": None}
    assert typed[2] == {"qty": None, "due": None, "ok": None}
    assert typed[0] == {"qty": 1, "due": date(2026, 10, 15), "ok": True}


def test_a_blank_cell_of_a_text_column_stays_an_empty_string() -> None:
    typed = list(csv_types.typed_rows(_rows("n,note\n1,a\n2,\n")))
    assert [row["note"] for row in typed] == ["a", ""]


def test_a_column_of_only_blanks_stays_text_with_its_empty_strings() -> None:
    typed = list(csv_types.typed_rows(_rows("n,empty\n1,\n2,\n")))
    assert [row["empty"] for row in typed] == ["", ""]


def test_booleans_are_read_in_any_case() -> None:
    typed = list(csv_types.typed_rows(_rows("flag\nTrue\nFALSE\ntrue\n")))
    assert [row["flag"] for row in typed] == [True, False, True]


def test_dates_load_as_python_dates() -> None:
    typed = list(csv_types.typed_rows(_rows("day\n2026-10-15\n2026-01-02\n")))
    assert [row["day"] for row in typed] == [date(2026, 10, 15), date(2026, 1, 2)]


def test_timestamps_with_an_offset_load_in_utc_and_without_one_load_naive() -> None:
    with_offset = list(csv_types.typed_rows(_rows("at\n2026-10-15T09:00:00Z\n2026-10-15 16:00:00+07:00\n")))
    assert [row["at"] for row in with_offset] == [
        datetime(2026, 10, 15, 9, 0, tzinfo=timezone.utc),
        datetime(2026, 10, 15, 9, 0, tzinfo=timezone.utc),
    ]
    naive = list(csv_types.typed_rows(_rows("at\n2026-10-15 09:00:00\n2026-10-15T10:30:00.250\n")))
    assert [row["at"] for row in naive] == [datetime(2026, 10, 15, 9, 0), datetime(2026, 10, 15, 10, 30, 0, 250000)]
    assert all(row["at"].tzinfo is None for row in naive)


def test_a_timestamp_column_mixing_offsets_and_none_stays_text() -> None:
    typed = list(csv_types.typed_rows(_rows("at\n2026-10-15T09:00:00Z\n2026-10-15 09:00:00\n")))
    assert [row["at"] for row in typed] == ["2026-10-15T09:00:00Z", "2026-10-15 09:00:00"]


def test_a_column_with_one_non_number_value_stays_text_for_every_row() -> None:
    typed = list(csv_types.typed_rows(_rows("code\n1\n2\nn/a\n")))
    assert [row["code"] for row in typed] == ["1", "2", "n/a"]


def test_a_date_the_calendar_does_not_have_keeps_its_column_as_text() -> None:
    typed = list(csv_types.typed_rows(_rows("day\n2026-10-15\n2026-13-01\n")))
    assert [row["day"] for row in typed] == ["2026-10-15", "2026-13-01"]


def test_an_integer_past_sixty_four_bits_keeps_its_column_as_text() -> None:
    typed = list(csv_types.typed_rows(_rows("big\n1\n99999999999999999999\n")))
    assert [row["big"] for row in typed] == ["1", "99999999999999999999"]


def test_the_columns_are_typed_one_by_one_over_every_row() -> None:
    kinds = csv_types.column_kinds(_rows("order_id,amount,placed,note\n1,9.5,2026-10-15,x\n2,10,2026-10-16,y\n"))
    assert kinds == {"order_id": "integer", "amount": "number", "placed": "date", "note": "string"}


def test_a_row_longer_than_its_header_keeps_its_extra_cells_as_they_were() -> None:
    typed = list(csv_types.typed_rows(_rows("a\n1,extra\n2\n")))
    assert typed[0] == {"a": 1, None: ["extra"]}
    assert typed[1] == {"a": 2}


def test_a_short_row_gives_none_for_the_cell_it_lacks() -> None:
    typed = list(csv_types.typed_rows(_rows("a,b\n1,2\n3\n")))
    assert typed == [{"a": 1, "b": 2}, {"a": 3, "b": None}]


def test_a_file_with_no_rows_gives_no_rows() -> None:
    assert list(csv_types.typed_rows(_rows("a,b\n"))) == []


# --- a table that already exists keeps its column types (SRC-74, D4 and D5) ---------------


def _bronze(name: str) -> str:
    return name.lower().replace(" ", "_")


def test_a_column_the_table_holds_as_text_takes_the_files_own_text() -> None:
    text = "order_id,zip,amount\n1,007,1.50\n2,01234,2\n"
    typed = list(csv_types.typed_rows_for_table(_rows(text), {"order_id": "string", "zip": "string"}, _bronze))
    assert typed == [
        {"order_id": "1", "zip": "007", "amount": 1.5},
        {"order_id": "2", "zip": "01234", "amount": 2.0},
    ]


def test_a_blank_cell_of_a_column_the_table_holds_as_text_stays_an_empty_string() -> None:
    typed = list(csv_types.typed_rows_for_table(_rows("n,m\n1,a\n,b\n"), {"n": "string"}, _bronze))
    assert [row["n"] for row in typed] == ["1", ""]


def test_a_column_the_table_holds_typed_takes_the_files_values_of_that_type() -> None:
    held = {"order_id": "long", "amount": "double", "ok": "boolean", "day": "date", "at": "timestamp"}
    text = "order_id,amount,ok,day,at\n1,2,true,2026-10-15,2026-10-15 09:00:00\n3,4.5,false,2026-10-16,2026-10-16 09:00:00\n"
    typed = list(csv_types.typed_rows_for_table(_rows(text), held, _bronze))
    assert typed[0] == {
        "order_id": 1,
        "amount": 2.0,
        "ok": True,
        "day": date(2026, 10, 15),
        "at": datetime(2026, 10, 15, 9, 0),
    }
    assert type(typed[0]["amount"]) is float, "a whole number written to a double column is a float"


def test_a_column_names_are_matched_to_the_table_by_their_bronze_spelling() -> None:
    typed = list(csv_types.typed_rows_for_table(_rows("Order Id\n007\n"), {"order_id": "string"}, _bronze))
    assert typed == [{"Order Id": "007"}]


def test_a_decimal_in_a_column_the_table_holds_as_bigint_fails_naming_the_column_and_the_types() -> None:
    import pytest

    with pytest.raises(csv_types.ColumnTypeMismatch) as failure:
        csv_types.typed_rows_for_table(_rows("order_id\n1\n2.5\n"), {"order_id": "long"}, _bronze)
    assert failure.value.column == "order_id"
    assert "long" in str(failure.value) and "number" in str(failure.value)


def test_a_mismatch_is_raised_when_the_rows_are_prepared_not_when_the_first_one_is_read() -> None:
    import pytest

    with pytest.raises(csv_types.ColumnTypeMismatch):
        csv_types.typed_rows_for_table(_rows("day\nsoon\n"), {"day": "date"}, _bronze)


def test_a_mismatch_message_never_carries_a_cell_value() -> None:
    import pytest

    with pytest.raises(csv_types.ColumnTypeMismatch) as failure:
        csv_types.typed_rows_for_table(_rows("qty\n1\nsecret-cell-value\n"), {"qty": "long"}, _bronze)
    assert "secret-cell-value" not in str(failure.value)


def test_a_column_blank_in_every_row_fits_a_typed_column_as_nulls() -> None:
    typed = list(csv_types.typed_rows_for_table(_rows("n,qty\n1,\n2,\n"), {"qty": "long"}, _bronze))
    assert [row["qty"] for row in typed] == [None, None]


def test_a_column_the_table_does_not_have_yet_is_typed_by_the_file() -> None:
    typed = list(csv_types.typed_rows_for_table(_rows("n,extra\n1,5\n"), {"n": "long"}, _bronze))
    assert typed == [{"n": 1, "extra": 5}]


def test_csv_rows_read_the_file_when_asked_and_once_for_a_table_check() -> None:
    reads = []

    def read():
        reads.append(1)
        return _rows("n\n1\n")

    source = csv_types.CsvRows(read)
    assert reads == []
    assert list(source) == [{"n": 1}]
    assert list(source.for_table({"n": "string"}, _bronze)) == [{"n": "1"}]
    assert len(reads) == 2
