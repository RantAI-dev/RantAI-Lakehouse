"""dagster/dispar_orchestrate/adapters/folder.py -- a folder of CSV files as one
source object (`SRC-78`, decisions D1, D5 and D7).

A `files` or `sftp` object whose name ends in `/` means every `.csv` file
directly under that prefix or directory, not the ones below it. The adapters
list their own store (`files.open_folder`, `sftp.open_folder`); this module owns
what is the same for both: which entries count, the bounds, the fingerprint a
`new_files` load compares, and the two columns every row carries so that a file's
rows can be found and removed.

The bounds are refusals, never a partial read: a folder that lists more than
`MAX_LISTED_ENTRIES` fails the run, and a file over the adapter's size cap fails
it too. Every message here is fixed text: a file name or a value from the source
never goes into one.
"""

from __future__ import annotations

from collections.abc import Callable, Mapping
from dataclasses import dataclass

from dispar_orchestrate import ssrf_guard
from dispar_orchestrate.adapters.history import SOURCE_FINGERPRINT_COLUMN
from dispar_orchestrate.adapters.sink import bronze_column_names

# `SRC-78` D7: the most entries a folder may list, and the most files one run loads.
MAX_LISTED_ENTRIES = 100_000
MAX_FILES_PER_RUN = 1_000

# `SRC-78` D5: reserved names, like the history columns of `SRC-10`.
SOURCE_FILE_COLUMN = "_source_file"
FINGERPRINT_COLUMN = SOURCE_FINGERPRINT_COLUMN
FILE_COLUMNS = (SOURCE_FILE_COLUMN, FINGERPRINT_COLUMN)


class FolderRefused(ValueError):
    """A folder that cannot be loaded as asked. The message is fixed text."""


@dataclass(frozen=True)
class ListedFile:
    """One `.csv` file of a folder. `file` is the object key or the remote path;
    `fingerprint` changes when the file changes (`SRC-78` D2); `modified` is the
    source's own time in seconds, used only to load the oldest first."""

    file: str
    fingerprint: str
    size: int
    modified: float


@dataclass(frozen=True)
class OpenFolder:
    """A listed folder. `files` is sorted by name; `read` returns one file's text
    rows. `resolved` is the checked address the load has to pin while it reads
    (`None` when the adapter needs no pin at read time)."""

    files: tuple[ListedFile, ...]
    read: Callable[[ListedFile], list[dict]]
    resolved: ssrf_guard.ResolvedAddress | None


def is_folder_object(name: str) -> bool:
    """`SRC-78` D1: a name ending in `/`. The same rule as `is_folder_object` in
    `rust/crates/lakehouse-store/src/ingest_spec.rs`."""
    return name.endswith("/")


def check_listing_size(entries: int) -> None:
    """# Errors

    Raises `FolderRefused` when the folder lists more than `MAX_LISTED_ENTRIES`
    entries (`SRC-78` D7)."""
    if entries > MAX_LISTED_ENTRIES:
        raise FolderRefused(
            f"the folder lists more than {MAX_LISTED_ENTRIES} entries: split it into smaller folders"
        )


def is_csv_name(name: str) -> bool:
    return name.lower().endswith(".csv")


def with_file_columns(header: list[str] | None, rows: list[Mapping], listed: ListedFile) -> list[dict]:
    """`rows` of one file with `_source_file` and `_source_file_fingerprint`
    (`SRC-78` D5).

    # Errors

    Raises `FolderRefused` when the file's own header uses one of the two names
    (in any spelling that lands on the same Bronze column): writing over it would
    lose the file's data.

    Both values are rows' text before the load types its columns (`SRC-74`), and
    both stay text: a listed file ends in `.csv` and a fingerprint holds a `:`."""
    if header and set(bronze_column_names(header)) & set(FILE_COLUMNS):
        raise FolderRefused(
            f"a file of the folder has its own column named {SOURCE_FILE_COLUMN} or {FINGERPRINT_COLUMN}: "
            "those names are reserved for folder loads"
        )
    return [{**row, SOURCE_FILE_COLUMN: listed.file, FINGERPRINT_COLUMN: listed.fingerprint} for row in rows]
