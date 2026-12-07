"""Real incremental materialization for a compiled authored pipeline (BLD-12).

`authored_factory.py` asks the API for the statement a stored definition
compiles to, then calls this module to write its output. The factory used to
always stage the whole result and `EXCHANGE TABLES` it into the target: safe,
but every run paid full-scan cost and a downstream reader saw a complete
replacement even when one row had changed. This module keeps that atomic
full rebuild as the fallback and adds two incremental strategies:

* ``append`` — insert only rows whose cursor is newer than the live target's
  watermark. For immutable logs and events.
* ``partition_replace`` — compute a partition-aligned lower bound, stage the
  rows at or after it, and replace only the partitions the stage touched. For
  mutable tables, rollups and late-arriving data, where a row that arrived
  after yesterday's run must correct yesterday's partition.

Both strategies stage into ``__staging_<table>`` first. A failed or timed-out
source read leaves the live target completely untouched; that is the whole
reason for the extra table rather than inserting into the live one.

# Fail closed

Every value interpolated into SQL here is either a server-controlled,
validated identifier (zone/table/cursor column) or a typed literal built from
the live watermark. The cursor column is re-checked against
``authored_factory._is_safe_ch_identifier`` and must be present in the
compiled SELECT's output; ``partition_replace`` further requires a NON-NULLABLE
Date or DateTime cursor (``LowCardinality`` is unwrapped, but ``Nullable`` is
refused because ClickHouse rejects it in ``PARTITION BY`` / ``ORDER BY``). A
condition this build cannot execute raises ``AuthoredJobError``, which the factory wraps
in a non-retryable ``Failure`` — an unsupported config will not change
between attempts, so retrying it only burns the op's retry budget.

# Self-healing fallback

A full atomic rebuild runs when any of these holds: the kind is ``batch``, a
full refresh was requested, the target does not exist yet, the live column
schema differs from the compiled SELECT, the live partition key differs from
the configured one, or the target is empty. The last three make a definition
edit (or a first run after a manual cleanup) self-heal instead of appending
into a table with the wrong shape.

No fabricated metrics: ``rows`` is the actual row count written by this run
(the rebuilt table's row count for ``full``, the staged rows inserted for
``append``, and the staged rows committed into the replaced partitions for
``partition_replace`` — never a net delta that reports 0 or a negative number
when an overwrite keeps or shrinks the table size), and ``partitions_replaced``
is the count of partition ids actually replaced, not a guessed number.

# Two phases, so a check can run before anything is published (BLD-17 P6)

``write_incrementally`` is now a thin composition of two halves:

* ``prepare_write`` runs every decision and every statement up to and
  including the staging ``INSERT`` — including, for ``partition_replace``,
  the ``system.parts`` read that decides which partitions a commit would
  replace. Nothing it does is visible to a reader: the live table keeps its
  rows and, on a first run, the live table is not created yet (F4).
* ``commit_write`` runs the one set of statements that makes the staged rows
  live (``EXCHANGE TABLES`` for a full rebuild, the ``INSERT ... SELECT`` for
  an append, the ``REPLACE PARTITION`` statements for a partition replace),
  reads the after-count/watermark, and drops the staging table.
* ``abort_write`` drops the staging table and leaves the live one untouched.

The orchestrator's op between the two is the API's ``publish-check`` (BLD-17
D5): it compares the staged columns with the live ones and runs the blocking
quality rules, and only a ``publish: true`` answer reaches ``commit_write``.
P6's limit is honest: the commits are one per table, so a crash between two
commits can leave one table new and another old — ClickHouse has no
multi-table transaction. ``write_incrementally`` keeps its one-call shape (and
every existing caller and test) by composing the two halves and aborting on
an exception.
"""

from __future__ import annotations

import re
from dataclasses import dataclass
from typing import Any

from dispar_orchestrate.bronze_catalog import ClickHouseTarget, _sql_string_literal


def _ch_exec(target: ClickHouseTarget, statement: str) -> None:
    """Go through the factory's own names so its existing tests (which patch
    `authored_factory._ch_exec` / `_ch_query_json`) keep intercepting every
    statement. Looked up at CALL time, not import time, so the lazy import
    cannot create a cycle with `authored_factory.py`."""
    from dispar_orchestrate import authored_factory

    authored_factory._ch_exec(target, statement)


def _ch_query_json(target: ClickHouseTarget, statement: str) -> list[dict]:
    """See [`_ch_exec`] — same late lookup, same reason."""
    from dispar_orchestrate import authored_factory

    return authored_factory._ch_query_json(target, statement)

# The cursor column checked at the API boundary can be at most 128 characters.
MAX_CURSOR_CHARS = 128
MAX_LOOKBACK_HOURS = 720
PARTITION_ID_SAFE = re.compile(r"^[0-9A-Za-z_-]+$")


@dataclass(frozen=True)
class IncrementalConfig:
    """What the API's `compile` payload says about this pipeline's write."""

    kind: str
    column: str | None
    strategy: str
    partition_granularity: str
    lookback_hours: int
    full_refresh: bool = False

    @classmethod
    def from_payload(
        cls,
        definition: dict[str, Any],
        full_refresh: bool = False,
    ) -> IncrementalConfig:
        """Read the BLD-12 fields from a runnable definition or compile answer.

        A row written before migration `0156` has no strategy fields; it is
        treated as a batch pipeline, which is the behaviour it had.
        """
        return cls(
            kind=str(definition.get("kind") or "batch"),
            column=definition.get("incrementalColumn"),
            strategy=str(definition.get("incrementalStrategy") or "append"),
            partition_granularity=str(definition.get("partitionGranularity") or "day"),
            lookback_hours=int(definition.get("lookbackHours") or 0),
            full_refresh=full_refresh,
        )


@dataclass(frozen=True)
class MaterializationResult:
    """The honest outcome of one write, ready for an AssetMaterialization."""

    rows: int
    materialization_mode: str
    full_reason: str | None = None
    incremental_column: str | None = None
    watermark_before: Any = None
    watermark_after: Any = None
    partitions_replaced: int = 0

    def metadata(self) -> dict[str, Any]:
        """Dagster metadata: only the conditional keys that apply to this run."""
        out: dict[str, Any] = {
            "rows": self.rows,
            "materialization_mode": self.materialization_mode,
            "partitions_replaced": self.partitions_replaced,
        }
        if self.full_reason is not None:
            out["full_refresh_reason"] = self.full_reason
        if self.incremental_column is not None:
            out["incremental_column"] = self.incremental_column
        # Dagster metadata entries cannot carry a raw None; an unmeasured
        # watermark is omitted rather than reported as a fabricated value.
        if self.watermark_before is not None:
            out["watermark_before"] = self.watermark_before
        if self.watermark_after is not None:
            out["watermark_after"] = self.watermark_after
        return out


@dataclass(frozen=True)
class PreparedWrite:
    """Everything one table's write needs between its staging and its commit.

    ``prepare_write`` fills this after the staging table holds the run's new
    rows; ``commit_write`` reads it and runs ``commit_statements`` (already
    built with validated identifiers and typed literals); ``abort_write``
    only needs the zone/table. ``rows`` is the STAGED row count, which is
    what ``partition_replace``/``append`` publish and what the API's
    publish-check uses to skip an empty batch (BLD-17 P16).
    """

    zone: str
    table: str
    staging: str
    #: ``full``, ``append`` or ``partition_replace`` — the strategy this run
    #: ends with, after every fallback above it.
    mode: str
    #: Why a full rebuild ran, for ``MaterializationResult.full_reason``.
    full_reason: str | None
    rows: int
    #: The cursor column the result reports, or ``None``.
    result_column: str | None
    #: The live row count before this run touched it.
    before: int
    #: The live watermark before this run, when it is meaningful.
    watermark_before: Any
    #: The statements ``commit_write`` runs, in order.
    commit_statements: tuple[str, ...]
    #: The partition ids ``partition_replace`` replaces (in order).
    partitions: tuple[str, ...] = ()


def _helpers() -> tuple[type[RuntimeError], Any, Any, Any]:
    """Lazy imports: `authored_factory.py` imports this module at load time,
    so importing it back at module scope would be a cycle. By the time a run
    calls this the factory is fully loaded."""
    from dispar_orchestrate.authored_factory import (
        AuthoredJobError,
        _canonical_clickhouse_zone,
        _is_safe_ch_identifier,
        _reading,
    )

    return AuthoredJobError, _is_safe_ch_identifier, _reading, _canonical_clickhouse_zone


def _refuse(message: str) -> RuntimeError:
    """A non-retryable config refusal, raised as the factory's own error type."""
    error_type, _, _, _ = _helpers()
    return error_type(message)


def _engine_clause(config: IncrementalConfig, column: str) -> str:
    """The target's engine clause. Batch and append keep the original
    `MergeTree ORDER BY tuple()`; partition_replace partitions by the cursor
    so an `ALTER TABLE ... REPLACE PARTITION` can address a whole time window."""
    if config.kind == "incremental" and config.strategy == "partition_replace":
        function = "toYYYYMMDD" if config.partition_granularity == "day" else "toYYYYMM"
        return (
            f"ENGINE = MergeTree PARTITION BY {function}(`{column}`) "
            f"ORDER BY (`{column}`)"
        )
    return "ENGINE = MergeTree ORDER BY tuple()"


def _normalized_partition_key(expression: str | None) -> str:
    """Compare a live `system.tables.partition_key` with the expected one
    without letting backticks or whitespace decide the answer."""
    if not expression:
        return ""
    return expression.replace("`", "").replace(" ", "").strip()


def _expected_partition_key(config: IncrementalConfig, column: str) -> str:
    if config.kind == "incremental" and config.strategy == "partition_replace":
        function = "toYYYYMMDD" if config.partition_granularity == "day" else "toYYYYMM"
        return _normalized_partition_key(f"{function}(`{column}`)")
    return ""


def _base_type(ch_type: str) -> str:
    """Unwrap `Nullable(...)` / `LowCardinality(...)` to the underlying type."""
    result = ch_type.strip()
    for wrapper in ("Nullable", "LowCardinality"):
        prefix = f"{wrapper}("
        while result.startswith(prefix) and result.endswith(")"):
            result = result[len(prefix) : -1].strip()
    return result


def _is_date_type(ch_type: str) -> bool:
    base = _base_type(ch_type)
    return base == "Date" or base == "Date32" or base.startswith("DateTime")


def _is_nullable(ch_type: str) -> bool:
    """Whether a ClickHouse cursor type can hold NULL. `Nullable(...)` in a
    `PARTITION BY` / `ORDER BY` is rejected by the engine (Code 44), so
    `partition_replace` must refuse such a column rather than send DDL that
    fails on the live table. `LowCardinality(Nullable(...))` is nullable too."""
    result = ch_type.strip()
    while result.startswith("LowCardinality(") and result.endswith(")"):
        result = result[len("LowCardinality(") : -1].strip()
    return result.startswith("Nullable(") and result.endswith(")")


def _literal(value: Any, ch_type: str) -> str:
    """A typed ClickHouse literal for the live watermark. A raw value is
    NEVER interpolated: strings go through `_sql_string_literal`, dates and
    UUIDs through their own cast, numbers through `int()` first."""
    base = _base_type(ch_type)
    text = str(value)
    if base in ("Date", "Date32"):
        cast = "toDate" if base == "Date" else "toDate32"
        return f"{cast}({_sql_string_literal(text)})"
    if base == "DateTime" or base.startswith("DateTime("):
        # `DateTime('UTC')` and other timezone-aware spellings are still a
        # DateTime; the literal carries the watermark's text and ClickHouse
        # applies the column's own timezone when it casts it.
        return f"toDateTime({_sql_string_literal(text)})"
    if base.startswith("DateTime64"):
        precision = "3"
        if base.endswith(")") and "(" in base:
            precision = base[base.index("(") + 1 : -1].split(",")[0]
        return f"parseDateTime64BestEffort({_sql_string_literal(text)}, {precision})"
    if base == "UUID":
        return f"toUUID({_sql_string_literal(text)})"
    if base.startswith("UInt"):
        try:
            number = int(value)
        except (TypeError, ValueError) as exc:
            raise _refuse("the incremental cursor's watermark is not an unsigned integer") from exc
        if number < 0:
            raise _refuse("the incremental cursor's watermark is not a valid unsigned integer")
        # `toInt64` would overflow for a UInt64 watermark above i64::MAX.
        return f"toUInt64({number})"
    if base.startswith("Int"):
        try:
            number = int(value)
        except (TypeError, ValueError) as exc:
            raise _refuse("the incremental cursor's watermark is not an integer") from exc
        return f"toInt64({number})"
    if base.startswith("Float"):
        try:
            number = float(value)
        except (TypeError, ValueError) as exc:
            raise _refuse("the incremental cursor's watermark is not a number") from exc
        return f"toFloat64({number})"
    if base == "String":
        return _sql_string_literal(text)
    raise _refuse("unsupported incremental cursor type for a typed watermark literal")


def _table_exists(target: ClickHouseTarget, zone: str, table: str) -> bool:
    rows = _ch_query_json(
        target,
        "SELECT count() AS n FROM system.tables WHERE database = "
        f"{_sql_string_literal(zone)} AND name = {_sql_string_literal(table)}",
    )
    return bool(rows) and int(rows[0]["n"]) > 0


def _live_columns(target: ClickHouseTarget, zone: str, table: str) -> list[tuple[str, str]]:
    rows = _ch_query_json(
        target,
        "SELECT name, type FROM system.columns WHERE database = "
        f"{_sql_string_literal(zone)} AND table = {_sql_string_literal(table)} "
        "ORDER BY position",
    )
    return [(str(row["name"]), str(row["type"])) for row in rows]


def _live_partition_key(target: ClickHouseTarget, zone: str, table: str) -> str:
    rows = _ch_query_json(
        target,
        "SELECT partition_key FROM system.tables WHERE database = "
        f"{_sql_string_literal(zone)} AND name = {_sql_string_literal(table)}",
    )
    return _normalized_partition_key(str(rows[0]["partition_key"]) if rows else None)


def _compiled_columns(
    target: ClickHouseTarget,
    zone: str,
    table: str,
    select_sql: str,
    reads_iceberg: bool,
) -> list[tuple[str, str]]:
    """Describe the compiled SELECT through a zero-row probe table. A source
    read that fails leaves no probe behind (`DROP` is in the `finally`), and
    the live target is never touched."""
    _, _, _reading, _ = _helpers()
    probe = f"__probe_{table}"
    # The probe runs before any full rebuild, so on a first run into a brand
    # new zone the database does not exist yet. ClickHouse also requires an
    # ENGINE on `CREATE TABLE ... AS SELECT ... LIMIT 0`.
    _ch_exec(target, f"CREATE DATABASE IF NOT EXISTS {zone}")
    _ch_exec(target, f"DROP TABLE IF EXISTS {zone}.`{probe}`")
    try:
        _ch_exec(
            target,
            _reading(
                reads_iceberg,
                f"CREATE TABLE {zone}.`{probe}` ENGINE = MergeTree ORDER BY tuple() "
                f"AS {select_sql} LIMIT 0",
            ),
        )
        rows = _ch_query_json(target, f"DESCRIBE TABLE {zone}.`{probe}`")
        return [(str(row["name"]), str(row["type"])) for row in rows]
    finally:
        _ch_exec(target, f"DROP TABLE IF EXISTS {zone}.`{probe}`")


def _staging_name(table: str) -> str:
    return f"__staging_{table}"


def _count(target: ClickHouseTarget, zone: str, table: str) -> int:
    rows = _ch_query_json(target, f"SELECT count() AS n FROM {zone}.`{table}`")
    return int(rows[0]["n"]) if rows else 0


def _watermark(
    target: ClickHouseTarget, zone: str, table: str, column: str
) -> Any:
    rows = _ch_query_json(
        target,
        f"SELECT max(`{column}`) AS wm FROM {zone}.`{table}`",
    )
    return rows[0]["wm"] if rows else None


def _prepare_full(
    target: ClickHouseTarget,
    zone: str,
    table: str,
    select_sql: str,
    reads_iceberg: bool,
    config: IncrementalConfig,
    column: str | None,
    reason: str,
) -> PreparedWrite:
    """Stage a full rebuild. The LIVE table's creation is deliberately not
    here: it is the first statement ``commit_write`` runs (BLD-17 F4), so a
    first run that fails its checks publishes no empty table."""
    _, _, _reading, _ = _helpers()
    staging = _staging_name(table)
    clause = _engine_clause(config, column) if column is not None else _engine_clause(config, "")
    # The database is not a published object: create it here so a first run
    # into a brand-new zone can stage at all.
    _ch_exec(target, f"CREATE DATABASE IF NOT EXISTS {zone}")
    exists = _table_exists(target, zone, table)
    before = _count(target, zone, table) if exists else 0
    # The BEFORE watermark must be read while the live table still holds the
    # old rows; a first run, a schema change or an empty target has no
    # meaningful old cursor (and may not even have the column yet).
    watermark_before = (
        _watermark(target, zone, table, column)
        if column is not None
        and before > 0
        and reason not in ("first_run", "schema_changed", "empty_target")
        else None
    )
    _ch_exec(target, f"DROP TABLE IF EXISTS {zone}.`{staging}`")
    _ch_exec(
        target,
        _reading(
            reads_iceberg,
            f"CREATE TABLE {zone}.`{staging}` {clause} AS {select_sql} LIMIT 0",
        ),
    )
    _ch_exec(
        target,
        _reading(reads_iceberg, f"INSERT INTO {zone}.`{staging}` {select_sql}"),
    )
    return PreparedWrite(
        zone=zone,
        table=table,
        staging=staging,
        mode="full",
        full_reason=reason,
        rows=_count(target, zone, staging),
        result_column=column if config.kind == "incremental" else None,
        before=before,
        watermark_before=watermark_before,
        commit_statements=(
            _reading(
                reads_iceberg,
                f"CREATE TABLE IF NOT EXISTS {zone}.`{table}` {clause} "
                f"AS {select_sql} LIMIT 0",
            ),
            f"EXCHANGE TABLES {zone}.`{table}` AND {zone}.`{staging}`",
        ),
    )


def _prepare_append(
    target: ClickHouseTarget,
    zone: str,
    table: str,
    select_sql: str,
    reads_iceberg: bool,
    column: str,
    column_type: str,
    watermark: Any,
) -> PreparedWrite:
    """Stage only rows newer than the live watermark. The live insert is the
    commit, and an empty batch commits nothing."""
    _, _, _reading, _ = _helpers()
    staging = _staging_name(table)
    wm_expr = _literal(watermark, column_type)
    _ch_exec(target, f"DROP TABLE IF EXISTS {zone}.`{staging}`")
    _ch_exec(
        target,
        _reading(
            reads_iceberg,
            f"CREATE TABLE {zone}.`{staging}` ENGINE = MergeTree ORDER BY tuple() "
            f"AS {select_sql} LIMIT 0",
        ),
    )
    _ch_exec(
        target,
        _reading(
            reads_iceberg,
            f"INSERT INTO {zone}.`{staging}` SELECT * FROM ({select_sql}) "
            f"AS __bld12_src WHERE `{column}` > {wm_expr}",
        ),
    )
    delta = _count(target, zone, staging)
    statements: tuple[str, ...] = ()
    if delta > 0:
        statements = (f"INSERT INTO {zone}.`{table}` SELECT * FROM {zone}.`{staging}`",)
    return PreparedWrite(
        zone=zone,
        table=table,
        staging=staging,
        mode="append",
        full_reason=None,
        rows=delta,
        result_column=column,
        before=_count(target, zone, table),
        watermark_before=watermark,
        commit_statements=statements,
    )


def _window_start_expr(watermark: Any, column_type: str, config: IncrementalConfig) -> str:
    """A PARTITION-boundary lower bound, never a partial day or month. The
    lookback moves it back so late rows still land in a replaced partition."""
    wm_expr = _literal(watermark, column_type)
    function = "toStartOfDay" if config.partition_granularity == "day" else "toStartOfMonth"
    return f"{function}({wm_expr} - INTERVAL {config.lookback_hours} HOUR)"


def _prepare_partition_replace(
    target: ClickHouseTarget,
    zone: str,
    table: str,
    select_sql: str,
    reads_iceberg: bool,
    config: IncrementalConfig,
    column: str,
    column_type: str,
    watermark: Any,
) -> PreparedWrite:
    """Stage the window and read which partitions it touched. `system.parts`
    is the source of truth for that — no guessing from the watermark's own
    value (a late row can change the answer). The REPLACE statements are the
    commit."""
    _, _, _reading, _ = _helpers()
    staging = _staging_name(table)
    window_start = _window_start_expr(watermark, column_type, config)
    clause = _engine_clause(config, column)
    _ch_exec(target, f"DROP TABLE IF EXISTS {zone}.`{staging}`")
    _ch_exec(
        target,
        _reading(
            reads_iceberg,
            f"CREATE TABLE {zone}.`{staging}` {clause} AS {select_sql} LIMIT 0",
        ),
    )
    _ch_exec(
        target,
        _reading(
            reads_iceberg,
            f"INSERT INTO {zone}.`{staging}` SELECT * FROM ({select_sql}) "
            f"AS __bld12_src WHERE `{column}` >= {window_start}",
        ),
    )
    rows = _ch_query_json(
        target,
        "SELECT DISTINCT partition_id FROM system.parts WHERE database = "
        f"{_sql_string_literal(zone)} AND table = {_sql_string_literal(staging)} "
        "AND active = 1 ORDER BY partition_id",
    )
    replaced: list[str] = []
    for row in rows:
        partition_id = str(row["partition_id"])
        if not PARTITION_ID_SAFE.fullmatch(partition_id):
            raise _refuse("an unsafe ClickHouse partition id was returned by the staging table")
        replaced.append(partition_id)
    return PreparedWrite(
        zone=zone,
        table=table,
        staging=staging,
        mode="partition_replace",
        full_reason=None,
        rows=_count(target, zone, staging),
        result_column=column,
        before=_count(target, zone, table),
        watermark_before=watermark,
        commit_statements=tuple(
            f"ALTER TABLE {zone}.`{table}` REPLACE PARTITION ID "
            f"{_sql_string_literal(partition_id)} FROM {zone}.`{staging}`"
            for partition_id in replaced
        ),
        partitions=tuple(replaced),
    )


def prepare_write(
    target: ClickHouseTarget,
    target_zone: str,
    target_table: str,
    select_sql: str,
    reads_iceberg: bool,
    config: IncrementalConfig,
) -> PreparedWrite:
    """Stage one table's rows and decide how the commit will publish them.

    Every statement up to and including the staging ``INSERT`` runs here; the
    live table is untouched (and, on a first run, not created). See the module
    docstring for the two phases and P6's limit.

    # Errors

    `AuthoredJobError` for a cursor that is unsafe, absent from the compiled
    SELECT, or not a Date/DateTime under `partition_replace`, and for an
    out-of-range lookback. Transport and engine failures propagate as before
    (they may succeed on retry).
    """
    _, is_safe, _, canonical_zone = _helpers()
    # BLD-19: a stored definition can still say `gold`; canonicalise before
    # ANY statement is formatted so no DDL/query creates an orphan database.
    zone = canonical_zone(target_zone)
    column = config.column
    if config.kind == "incremental":
        if not column or len(column) > MAX_CURSOR_CHARS or not is_safe(column):
            raise _refuse("an unsafe incremental cursor column reached the writer")
        if config.strategy not in ("append", "partition_replace"):
            raise _refuse("unsupported incremental strategy")
        if config.partition_granularity not in ("day", "month"):
            raise _refuse("unsupported partition granularity")
        if not 0 <= config.lookback_hours <= MAX_LOOKBACK_HOURS:
            raise _refuse("lookbackHours is outside 0..720")
    else:
        column = None

    compiled: list[tuple[str, str]] = []
    if column is not None:
        compiled = _compiled_columns(target, zone, target_table, select_sql, reads_iceberg)
        types = dict(compiled)
        if column not in types:
            raise _refuse("the incremental cursor column is not in the compiled SELECT output")
        column_type = types[column]
        if config.strategy == "partition_replace":
            if not _is_date_type(column_type):
                raise _refuse(
                    "partition_replace requires a Date or DateTime cursor column; "
                    "use the append strategy for a numeric or text cursor"
                )
            if _is_nullable(column_type):
                raise _refuse(
                    "partition_replace requires a non-nullable Date or DateTime cursor column; "
                    "coalesce it in a SQL step or use the append strategy"
                )
    else:
        column_type = ""

    staging = _staging_name(target_table)
    try:
        return _prepare_with_decisions(
            target, zone, target_table, select_sql, reads_iceberg, config,
            column, column_type, compiled,
        )
    except BaseException:
        # The staging table may have been created before the failure (a
        # refused partition id, a source read that timed out): drop it, so the
        # next attempt's DROP IF EXISTS has nothing stale to trip over. The
        # live table was never touched.
        _ch_exec(target, f"DROP TABLE IF EXISTS {zone}.`{staging}`")
        raise


def _prepare_with_decisions(
    target: ClickHouseTarget,
    zone: str,
    target_table: str,
    select_sql: str,
    reads_iceberg: bool,
    config: IncrementalConfig,
    column: str | None,
    column_type: str,
    compiled: list[tuple[str, str]],
) -> PreparedWrite:
    """The strategy decisions of ``prepare_write``, split out so its staging
    cleanup wraps every one of them."""
    if config.kind != "incremental":
        return _prepare_full(
            target, zone, target_table, select_sql, reads_iceberg, config,
            None, "configured_batch",
        )
    if column is None:
        raise _refuse("the incremental cursor column is missing")
    if config.full_refresh:
        return _prepare_full(
            target, zone, target_table, select_sql, reads_iceberg, config,
            column, "requested",
        )
    exists = _table_exists(target, zone, target_table)
    if not exists:
        return _prepare_full(
            target, zone, target_table, select_sql, reads_iceberg, config,
            column, "first_run",
        )
    if _live_columns(target, zone, target_table) != compiled:
        return _prepare_full(
            target, zone, target_table, select_sql, reads_iceberg, config,
            column, "schema_changed",
        )
    if _live_partition_key(target, zone, target_table) != _expected_partition_key(config, column):
        return _prepare_full(
            target, zone, target_table, select_sql, reads_iceberg, config,
            column, "partition_key_changed",
        )
    # One query answers both the emptiness check and the watermark: a second
    # `SELECT max(...)` here would be a redundant read of the live table.
    state = _ch_query_json(
        target,
        f"SELECT count() AS n, max(`{column}`) AS wm FROM {zone}.`{target_table}`",
    )
    if not state or int(state[0]["n"]) == 0 or state[0]["wm"] is None:
        return _prepare_full(
            target, zone, target_table, select_sql, reads_iceberg, config,
            column, "empty_target",
        )
    wm = state[0]["wm"]
    if config.strategy == "append":
        return _prepare_append(
            target, zone, target_table, select_sql, reads_iceberg,
            column, column_type, wm,
        )
    return _prepare_partition_replace(
        target, zone, target_table, select_sql, reads_iceberg,
        config, column, column_type, wm,
    )


def commit_write(
    target: ClickHouseTarget,
    prepared: PreparedWrite,
) -> MaterializationResult:
    """Publish one prepared table's staged rows, and drop the staging table.

    Runs only the statements ``prepare_write`` decided; reads the after-count
    and watermark for the result. The staging table is dropped whatever
    happens, so a failed commit leaves nothing behind for the next run to
    trip over.

    # Errors

    Whatever the engine raises; the staging table is still dropped.
    """
    zone, table, staging = prepared.zone, prepared.table, prepared.staging
    try:
        if prepared.mode == "append":
            for statement in prepared.commit_statements:
                _ch_exec(target, statement)
            after = (
                _watermark(target, zone, table, prepared.result_column)
                if prepared.result_column is not None
                else None
            )
            return MaterializationResult(
                rows=prepared.rows,
                materialization_mode="incremental_append",
                incremental_column=prepared.result_column,
                watermark_before=prepared.watermark_before,
                watermark_after=after,
            )
        for statement in prepared.commit_statements:
            _ch_exec(target, statement)
        watermark_after = (
            _watermark(target, zone, table, prepared.result_column)
            if prepared.result_column is not None
            else None
        )
        if prepared.mode == "full":
            # BLD-26 (LH-BLD-15-03 finding 2, LH-BLD-15-05): a full rebuild
            # writes the entire swapped-in table (`after_count`), not the net
            # delta `after_count - before` (which reported 0 whenever a rebuild
            # wrote the same number of rows, and negative when rows shrank).
            after_count = _count(target, zone, table)
            return MaterializationResult(
                rows=after_count,
                materialization_mode="full",
                full_reason=prepared.full_reason,
                incremental_column=prepared.result_column,
                watermark_before=prepared.watermark_before,
                watermark_after=watermark_after,
            )
        # BLD-26: for `partition_replace`, `prepared.rows` is the exact count
        # of staged rows committed into the replaced partitions via
        # `REPLACE PARTITION ID ... FROM staging`, not the table-wide net delta.
        return MaterializationResult(
            rows=prepared.rows,
            materialization_mode="incremental_partition_replace",
            incremental_column=prepared.result_column,
            watermark_before=prepared.watermark_before,
            watermark_after=watermark_after,
            partitions_replaced=len(prepared.partitions),
        )
    finally:
        _ch_exec(target, f"DROP TABLE IF EXISTS {zone}.`{staging}`")


def abort_write(target: ClickHouseTarget, prepared: PreparedWrite) -> None:
    """Drop a prepared (but never committed) staging table.

    The live table is untouched by ``prepare_write``, so this is all a refused
    or failed run has to undo.
    """
    _ch_exec(target, f"DROP TABLE IF EXISTS {prepared.zone}.`{prepared.staging}`")


def write_incrementally(
    target: ClickHouseTarget,
    target_zone: str,
    target_table: str,
    select_sql: str,
    reads_iceberg: bool,
    config: IncrementalConfig,
) -> MaterializationResult:
    """Materialize `select_sql` into `target_zone.target_table` as configured.

    The one-call composition of ``prepare_write`` and ``commit_write``, kept
    for every caller that has no check to run between them (and every existing
    test). A failure anywhere aborts the staging table before re-raising.

    # Errors

    `AuthoredJobError` for a config this build cannot execute (see
    ``prepare_write``); transport and engine failures propagate as before.
    """
    prepared = prepare_write(
        target, target_zone, target_table, select_sql, reads_iceberg, config
    )
    try:
        return commit_write(target, prepared)
    except BaseException:
        abort_write(target, prepared)
        raise
