"""dagster/dispar_orchestrate/adapters/csv_types.py -- the types a CSV file's
columns are loaded with (`SRC-74`, QA `LH-SRC-6-46` and `LH-SRC-6-51`).

Why this module exists: the S3 and SFTP adapters read a CSV with `csv.DictReader`,
which gives every cell as `str`, so `dlt` created every Bronze column as text, while
the Table finder's preview (`discover.csv_columns`) typed the same cells with
`infer_text_type` and told the person "types are inferred from a sample: they are
what the first load will create". The preview and the load now use ONE inference,
this module's `infer_text_type` (moved here from `discover.py`, which imports it
back under the same name; the helper cannot live in `discover.py`, because that
module imports the adapters and the adapters would import it back).

What a column becomes (the load looks at EVERY value of the file, not a sample: a
load already holds the whole file in memory, see `files.py`'s size cap):

| inferred    | value written                             | Bronze type |
|-------------|-------------------------------------------|-------------|
| `integer`   | `int` (a 64-bit value; else text)         | `bigint`    |
| `number`    | `float`                                   | `double`    |
| `boolean`   | `bool` (`true`/`false`, any case)         | `boolean`   |
| `date`      | `datetime.date`                           | `date`      |
| `timestamp` | `datetime` (UTC with an offset, naive without) | `timestamp` |
| `string`    | the text, unchanged                       | text        |

A blank cell of a typed column is `None`; a blank cell of a `string` column stays
`""` (the signed upload decision: an empty text cell stays an empty string).

Where the load is more honest than the preview's regular expressions: a column the
preview calls `date` or `timestamp` whose values the standard library cannot read
(`2026-13-01`), an `integer` that does not fit 64 bits, and a `timestamp` column that
mixes values with an offset and values without one all load as text, never as a
guess. This module never logs or raises a cell's value.

A table that already exists keeps its column types (decisions D4 and D5). Tables
made before this change hold text for these columns, and a later load must still
work and must not change them: a column the table holds as text takes the file's own
text (`007` stays `007`, `1.50` stays `1.50`), never a number written back as text.
A column the table holds as `bigint`, `double`, `boolean`, `date` or `timestamp`
takes the file's values only if every one of them is of that type (a whole number
fits a `double`); otherwise the load fails with `ColumnTypeMismatch` before it writes
anything. The schema-change decision (`SRC-8`, `column_gate.py`) is not that path: for
these adapters it runs after the load and holds nothing back. `typed_rows_for_table`
does this, given the table's types.
"""

from __future__ import annotations

import re
from collections.abc import Callable, Iterable, Iterator, Mapping
from datetime import date, datetime, timezone
from typing import Any

# The same patterns the preview has always used (`discover.py`, "Inferred types").
_DATE = re.compile(r"\d{4}-\d{2}-\d{2}")
_STAMP = re.compile(r"\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:?\d{2})?")

_INT64_MIN = -(2**63)
_INT64_MAX = 2**63 - 1


def infer_text_type(values: Iterable[str]) -> str:
    """The narrowest type every non-blank text value fits (a CSV cell).

    The ONE inference of the Table finder's preview and of the load of a CSV file
    (`SRC-74`, decision D1); `discover.py` re-exports it."""
    cells = [v.strip() for v in values if v is not None and v.strip()]
    if not cells:
        return "string"

    def fits(test: Callable[[str], bool]) -> bool:
        return all(test(cell) for cell in cells)

    def is_int(cell: str) -> bool:
        try:
            int(cell)
        except ValueError:
            return False
        return True

    def is_number(cell: str) -> bool:
        try:
            number = float(cell)
        except ValueError:
            return False
        return number == number and number not in (float("inf"), float("-inf"))

    if fits(is_int):
        return "integer"
    if fits(is_number):
        return "number"
    if fits(lambda cell: cell.lower() in ("true", "false")):
        return "boolean"
    if fits(lambda cell: bool(_DATE.fullmatch(cell))):
        return "date"
    if fits(lambda cell: bool(_STAMP.fullmatch(cell))):
        return "timestamp"
    return "string"


def _is_blank(cell: str | None) -> bool:
    return cell is None or not cell.strip()


def _convert(kind: str, cell: str) -> Any:
    """One non-blank cell as the Python value of its column's `kind`.

    # Errors

    Raises `ValueError` for a cell the standard library cannot read as `kind`, or an
    integer outside 64 bits. The message the library gives may quote the cell, so
    callers catch it and never pass it on."""
    text = cell.strip()
    if kind == "integer":
        number = int(text)
        if not _INT64_MIN <= number <= _INT64_MAX:
            raise ValueError("integer outside 64 bits")
        return number
    if kind == "number":
        return float(text)
    if kind == "boolean":
        return text.lower() == "true"
    if kind == "date":
        return date.fromisoformat(text)
    if kind == "timestamp":
        stamp = datetime.fromisoformat(text)
        return stamp.astimezone(timezone.utc) if stamp.tzinfo is not None else stamp
    raise ValueError("not a typed column")


def _typed_kind(kind: str, cells: list[str]) -> str:
    """`kind`, or `string` when some non-blank cell cannot be written as `kind`."""
    if kind == "string":
        return kind
    try:
        converted = [_convert(kind, cell) for cell in cells]
    except ValueError:
        return "string"
    if kind == "timestamp" and len({value.tzinfo is not None for value in converted}) > 1:
        # An offset in some values and none in others: which instant the naive ones
        # mean is not in the file, so the column stays as written.
        return "string"
    return kind


def column_kinds(rows: list[Mapping[str, str | None]]) -> dict[str, str]:
    """Each column's type (`infer_text_type`'s names, narrowed to `string` where a
    value cannot be written as that type), over every value of `rows`, in the order the
    columns first appear. A key that is not text (`csv.DictReader`'s `None` key for a
    row longer than its header) is not a column."""
    names: dict[str, None] = {}
    for row in rows:
        for name in row:
            if isinstance(name, str):
                names.setdefault(name, None)
    kinds: dict[str, str] = {}
    for name in names:
        values = [row[name] for row in rows if name in row and (row[name] is None or isinstance(row[name], str))]
        kind = infer_text_type(values)
        kinds[name] = _typed_kind(kind, [v for v in values if not _is_blank(v)])
    return kinds


class ColumnTypeMismatch(ValueError):
    """The table already holds a column as a type the file's values do not fit (`SRC-74`,
    decision D5): a `bigint` column and a file whose column has a decimal, a `date` column
    and a file with text in it. The load stops before it writes, rather than writing nulls
    or turning the column into another type behind the table's back. The message names the
    column and the two types and never a value."""

    def __init__(self, column: str, held: str, found: str) -> None:
        self.column = column
        super().__init__(
            f"column {column!r} is {held} in the table, but the values of the file are {found}: "
            "the load stopped before writing anything"
        )


# What each Iceberg type a table can hold accepts of the types the file's column was
# inferred as. A `double` column takes whole numbers too (they are written as floats).
_HELD_ACCEPTS: dict[str, tuple[str, ...]] = {
    "long": ("integer",),
    "int": ("integer",),
    "double": ("integer", "number"),
    "float": ("integer", "number"),
    "boolean": ("boolean",),
    "date": ("date",),
    "timestamp": ("timestamp",),
    "timestamptz": ("timestamp",),
}

# The kind of a column that is blank in every row while the table holds a typed column:
# its cells are `None`, as in any typed column, not empty text.
_BLANK = "blank"


def _fit_kinds(
    rows: list[Mapping[str, str | None]],
    kinds: dict[str, str],
    held: Mapping[str, str],
    normalize: Callable[[str], str],
) -> dict[str, str]:
    """`kinds`, with each column the table already holds written as the table holds it
    (`SRC-74`, decisions D4 and D5). A column the table keeps as text stays the file's own
    text, so an existing text table keeps loading as before (`007` stays `007`); a column
    the table holds typed must take every value of the file, or the load fails.

    # Errors

    Raises `ColumnTypeMismatch` (naming the column and the two types, never a value) for a
    column whose values do not fit the type the table holds it as."""
    fitted = dict(kinds)
    for name, kind in kinds.items():
        held_type = held.get(normalize(name))
        if held_type is None or held_type == "string":
            if held_type == "string":
                fitted[name] = "string"
            continue
        if kind == "string" and all(_is_blank(row.get(name)) for row in rows):
            fitted[name] = _BLANK
        elif kind not in _HELD_ACCEPTS.get(held_type, ()):
            raise ColumnTypeMismatch(name, held_type, kind)
        elif held_type in ("double", "float") and kind == "integer":
            fitted[name] = "number"
    return fitted


def _emit(rows: list[Mapping[str, str | None]], kinds: Mapping[str, str]) -> Iterator[dict[str, Any]]:
    for row in rows:
        typed: dict[Any, Any] = {}
        for name, cell in row.items():
            kind = kinds.get(name, "string") if isinstance(name, str) else "string"
            if kind == _BLANK:
                typed[name] = None
            elif kind == "string" or not (cell is None or isinstance(cell, str)):
                typed[name] = cell
            elif _is_blank(cell):
                typed[name] = None
            else:
                typed[name] = _convert(kind, cell)  # type: ignore[arg-type]
        yield typed


def typed_rows(rows: Iterable[Mapping[str, str | None]]) -> Iterator[dict[str, Any]]:
    """`rows` (`csv.DictReader`'s text rows) with each column's cells as its type's
    Python value, in the rows' own order. The whole input is read first: a column's type
    is that of ALL its values."""
    held = list(rows)
    yield from _emit(held, column_kinds(held))


def typed_rows_for_table(
    rows: Iterable[Mapping[str, str | None]],
    held: Mapping[str, str],
    normalize: Callable[[str], str],
) -> Iterator[dict[str, Any]]:
    """`typed_rows`, with the columns the table already has written as it holds them
    (`_fit_kinds`). Unlike `typed_rows`, the whole input is read and checked when this is
    CALLED, not when the first row is asked for, so a mismatch fails before the load starts
    (`dlt` would wrap it in its own step failure and the message would be lost).
    `held` maps a Bronze column name to its Iceberg type name; `normalize` maps a file's
    column name to its Bronze spelling.

    # Errors

    Raises `ColumnTypeMismatch`; see `_fit_kinds`."""
    text_rows = list(rows)
    return _emit(text_rows, _fit_kinds(text_rows, column_kinds(text_rows), held, normalize))


class CsvRows:
    """The rows of a CSV file (or of several files for one table), typed when read.

    `read` returns `csv.DictReader`-shaped text rows and is called only when the rows
    are first asked for, so an adapter keeps its read where it already was (for the S3
    adapter, inside the load's pinned resolution). Iterating gives `typed_rows` of
    them, every call a fresh read."""

    def __init__(self, read: Callable[[], Iterable[Mapping[str, str | None]]]) -> None:
        self._read = read

    def __iter__(self) -> Iterator[dict[str, Any]]:
        return typed_rows(self._read())

    def for_table(self, held: Mapping[str, str], normalize: Callable[[str], str]) -> Iterator[dict[str, Any]]:
        """The rows as a table that already exists holds its columns (`typed_rows_for_table`);
        reads the file now.

        # Errors

        Raises `ColumnTypeMismatch`."""
        return typed_rows_for_table(self._read(), held, normalize)
