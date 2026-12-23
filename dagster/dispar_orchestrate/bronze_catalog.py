"""Register a freshly-ingested Bronze table on the console's EXISTING
catalog surface — `lake.bronze_meta.dataset_catalog` /
`dataset_sync` / `dataset_column`, the exact tables
`rust/crates/lakehouse-api/src/routes/catalog.rs` (`GET /api/catalog`,
`GET /api/catalog/{id}`) and `routes/governance.rs`'s `classification`/
`lineage` handlers already read. This is deliberately the SAME mechanism
those routes already use, not a parallel one — see the task brief's
"do not invent a parallel mechanism."

# Why this module also creates the tables (`CREATE TABLE IF NOT EXISTS`)

`lake.bronze_meta.*` today only exists where `demo/clickhouse/04_registry.sql`
has been applied by hand (a demo/production deployment's own bootstrap) —
`docker-compose.yml` does not run any ClickHouse init SQL, so a fresh G3a
compose stack has no `lake` database at all. Rather than requiring the G3a
test to separately reproduce `demo/clickhouse/`'s schema (risking drift
from the schema the Rust routes actually query), this module creates the
three tables with the IDENTICAL column shapes `04_registry.sql` defines,
using `IF NOT EXISTS` — a no-op against a deployment where the demo/
production fixture already created them, and the thing that makes a bare
`docker compose up` stack's catalog surface actually work for a real
ingested table for the first time.

# R10 — single schema owner (`docs/plans/LAKEHOUSE-FOUNDATION-PLAN.md` §5)

The same tables are ALSO defined by `demo/clickhouse/04_registry.sql` (a
hand-applied demo/production bootstrap fixture, out of scope for this
build to edit). Historically both sides used a bare `CREATE TABLE IF NOT
EXISTS`, which is a silent no-op against a table the other side already
created with a different shape — exactly R10's failure mode: the console
would read wrong data with no error.

This module is now the schema's single owner: `EXPECTED_SCHEMAS` below is
the canonical column/engine/sorting-key definition every one of these
tables must have. `_assert_or_create_schema` either (a) creates the table
fresh — the bare-compose-stack bootstrap case `04_registry.sql` was never
applied for — or (b) if the table already exists (typically because
`04_registry.sql` created it by hand), reads its ACTUAL schema back from
`system.columns`/`system.tables` and raises loudly if it does not match
`EXPECTED_SCHEMAS` exactly, instead of silently trusting whatever is
there. A drift between this file and `04_registry.sql` now fails the
first Dagster run that touches the registry, rather than staying invisible
forever. See `ops/g3/g3_test.py`'s R10 regression case for a
demonstration of this firing on a deliberately mismatched table.
"""

from __future__ import annotations

import os
import re
from dataclasses import dataclass

import requests

# BLD-26 (LH-BLD-15-03): cap ClickHouse / execution error detail logged into
# Dagster MessageEvents and strip any embedded URL credentials or bearer tokens
# before raising or logging.
_MAX_ERROR_TEXT_CHARS = 1500
_URL_USERINFO_RE = re.compile(r"(https?://)[^\s/@]+@", re.IGNORECASE)
_QUERY_SECRET_RE = re.compile(
    r"([?&](?:password|passwd|pwd|token|access_token|secret|api_key|key)=)[^&\s]+",
    re.IGNORECASE,
)
_AUTH_TOKEN_RE = re.compile(r"\b(Bearer|Basic)\s+[^\s,;\"']+", re.IGNORECASE)


def _sanitize_error_text(text: str, *, max_len: int = _MAX_ERROR_TEXT_CHARS) -> str:
    """Strip credentials/tokens and bound length so error logs stay safe and readable."""
    cleaned = text.strip()
    if not cleaned:
        return ""
    cleaned = _URL_USERINFO_RE.sub(r"\1***@", cleaned)
    cleaned = _QUERY_SECRET_RE.sub(r"\1***", cleaned)
    cleaned = _AUTH_TOKEN_RE.sub(r"\1 ***", cleaned)
    if len(cleaned) > max_len:
        cleaned = cleaned[:max_len].rstrip() + "... (truncated)"
    return cleaned


def _raise_for_clickhouse_status(resp: requests.Response) -> None:
    """Call `resp.raise_for_status()` and include ClickHouse's HTTP error body
    (where SQL errors like `throwIf(...)` live) without exposing URL credentials
    or auth headers (`BLD-26` / `LH-BLD-15-03`)."""
    try:
        resp.raise_for_status()
    except requests.HTTPError as exc:
        status = getattr(resp, "status_code", None)
        reason = getattr(resp, "reason", None)
        prefix = f"ClickHouse HTTP {status}" if status is not None else "ClickHouse HTTP error"
        if isinstance(reason, str) and reason.strip():
            prefix = f"{prefix} {reason.strip()}"
        raw_body = getattr(resp, "text", None)
        body = _sanitize_error_text(raw_body) if isinstance(raw_body, str) else ""
        message = f"{prefix}: {body}" if body else prefix
        raise requests.HTTPError(message, response=resp, request=exc.request) from exc


class SchemaDriftError(RuntimeError):
    """Raised when an existing `lake.bronze_meta*` table's actual schema
    (columns, engine, or sorting key) does not match `EXPECTED_SCHEMAS` —
    R10: the registry schema now has exactly one owner (this module), and
    a mismatch is a loud failure rather than a silently-kept stale table.
    """


class SlugConflictError(RuntimeError):
    """Raised when the slug of a Bronze dataset is already registered in the
    SECONDARY registry (`lake.bronze_meta_sec.dataset_catalog`) — DATA-40 D2:
    one slug names one dataset (D1), so a slug the secondary registry holds
    cannot be registered in the primary one. The write is refused BEFORE any
    row is inserted, so the two registries never end up holding the same
    slug and the console never shows one dataset with two answers.
    """


def _env(name: str, default: str) -> str:
    value = os.environ.get(name, "").strip()
    return value if value else default


@dataclass(frozen=True)
class ClickHouseTarget:
    url: str
    user: str
    password: str

    @classmethod
    def from_env(cls) -> "ClickHouseTarget":
        return cls(
            url=_env("CH_URL", "http://clickhouse:8123"),
            user=_env("CH_USER", "default"),
            password=_env("CH_PASSWORD", ""),
        )

    def query_json(self, statement: str) -> list[dict]:
        """Run `statement` (a `SELECT`) and return its rows as dicts, via
        `FORMAT JSON`.

        The PUBLIC way to read rows from the warehouse: it belongs to the
        target, which holds the URL and the credentials, so every module
        that reads ClickHouse asks the target instead of reaching into
        this module's private helper (`AGENTS.md` rule 4 — use the helper
        that already exists, and do not reach into another module's
        private names)."""
        resp = requests.post(
            self.url,
            auth=(self.user, self.password),
            data=(statement.rstrip().rstrip(";") + "\nFORMAT JSON").encode("utf-8"),
            timeout=30,
        )
        _raise_for_clickhouse_status(resp)
        return resp.json().get("data", [])


@dataclass(frozen=True)
class TableSchema:
    """The canonical shape of one `lake.bronze_meta*` table: column
    (name, type) pairs in order, storage engine, and `ORDER BY` key
    columns — the exact facts R10 flags as able to drift silently between
    this file and `demo/clickhouse/04_registry.sql`."""

    table_name: str  # e.g. "bronze_meta.dataset_catalog" (the literal ClickHouse table name)
    columns: tuple[tuple[str, str], ...]
    engine: str
    order_by: tuple[str, ...]
    # Columns this table may be MISSING on a deployment that created it
    # before they existed. Empty for every table that has never grown a
    # column, so their behaviour is unchanged; a non-empty tuple is the
    # ADDITIVE path `_assert_or_create_schema` takes for an existing
    # table (see `_add_columns` for why it exists and what it must not
    # do).
    additive_columns: tuple[tuple[str, str], ...] = ()

    @property
    def create_ddl(self) -> str:
        cols_sql = ", ".join(f"{name} {ty}" for name, ty in self.columns)
        order_sql = self.order_by[0] if len(self.order_by) == 1 else f"({', '.join(self.order_by)})"
        return (
            f"CREATE TABLE IF NOT EXISTS lake.`{self.table_name}` ({cols_sql}) "
            f"ENGINE = {self.engine} ORDER BY {order_sql}"
        )


def _registry_schemas(prefix: str) -> tuple[TableSchema, ...]:
    return (
        TableSchema(
            table_name=f"{prefix}.dataset_catalog",
            columns=(
                ("slug", "String"),
                ("title", "String"),
                ("description", "String"),
                ("tier", "String"),
                ("updated_at", "String"),
                ("table_name", "String"),
            ),
            engine="ReplacingMergeTree",
            order_by=("slug",),
        ),
        TableSchema(
            table_name=f"{prefix}.dataset_sync",
            columns=(
                ("slug", "String"),
                ("title", "String"),
                ("description", "String"),
                ("table_name", "String"),
                ("total", "UInt64"),
                ("author", "String"),
                ("frekuensi", "String"),
                ("satuan", "String"),
                ("klasifikasi", "String"),
            ),
            engine="ReplacingMergeTree",
            order_by=("slug",),
        ),
        TableSchema(
            table_name=f"{prefix}.dataset_column",
            columns=(
                ("slug", "String"),
                ("key_asli", "String"),
                ("tipe", "String"),
                ("deskripsi", "String"),
            ),
            engine="ReplacingMergeTree",
            order_by=("slug", "key_asli"),
        ),
    )


_MAINTENANCE_RUN_SCHEMA = TableSchema(
    table_name="bronze_meta.maintenance_run",
    columns=(
        ("table_name", "String"),
        ("run_at", "String"),
        ("dry_run_deleted_data_files", "UInt64"),
        ("dry_run_deleted_manifest_files", "UInt64"),
        ("dry_run_deleted_manifest_lists", "UInt64"),
        ("applied_deleted_data_files", "UInt64"),
        ("applied_deleted_manifest_files", "UInt64"),
        ("applied_deleted_manifest_lists", "UInt64"),
        ("skipped_verbs", "String"),
        # ClickHouse 26.8 REFUSES `expire_snapshots` for catalog-backed
        # Iceberg tables (`Code: 48 ... not supported for Iceberg tables
        # backed by a transactional catalog` — deliberate: a REST catalog
        # should own snapshot expiry), and `remove_orphan_files` reclaims
        # unreferenced FILES, never accumulated SNAPSHOTS. Nothing in this
        # stack currently reclaims them (see
        # `dagster/dispar_orchestrate/maintenance.py`'s module doc for the
        # Lakekeeper Management API investigation that confirmed this is a
        # real, tracked gap, not an oversight). These three columns are
        # `maintenance.py::measure_snapshot_growth`'s per-run measurement of
        # that unbounded growth — snapshot/metadata-log entry counts read
        # straight from the Iceberg REST catalog's own table-metadata
        # document, so the growth is VISIBLE and trending in
        # `GET /api/governance/maintenance` history rather than silent.
        # `snapshot_growth_measured=0` distinguishes "measured, currently
        # zero" from "not measured this run" (e.g. a pre-R1/authz-disabled
        # stack with no `CH_OAUTH_CLIENT_ID` to mint a catalog read token
        # with) — a bare `0` in the count columns alone could not tell
        # those two apart.
        ("bronze_snapshot_count", "UInt64"),
        ("bronze_metadata_log_count", "UInt64"),
        ("snapshot_growth_measured", "UInt8"),
    ),
    engine="ReplacingMergeTree",
    order_by=("table_name", "run_at"),
)


# Every `lakehouse-api` catalog/governance query (`routes::catalog`,
# `routes::governance::classification`/`lineage`) `UNION ALL`s
# `bronze_meta.*` with `bronze_meta_sec.*` unconditionally — so both sets
# of tables must exist (even if `bronze_meta_sec.*` stays empty) or the
# UNION query itself fails with `UNKNOWN_TABLE`, which is exactly what a
# bare compose stack (no `demo/clickhouse/04_registry.sql` applied) hit
# during P3 verification before this module created both.
EXPECTED_SCHEMAS: tuple[TableSchema, ...] = (
    *_registry_schemas("bronze_meta"),
    *_registry_schemas("bronze_meta_sec"),
)


def _ch_exec(target: ClickHouseTarget, statement: str) -> None:
    resp = requests.post(
        target.url,
        auth=(target.user, target.password),
        data=statement.encode("utf-8"),
        timeout=30,
    )
    _raise_for_clickhouse_status(resp)


def _ch_query_json(target: ClickHouseTarget, statement: str) -> list[dict]:
    """Run `statement` (a `SELECT`) and return its rows as dicts, via
    `FORMAT JSON`.

    This module's own wrapper around `ClickHouseTarget.query_json`, which
    is the public method every other module uses. It stays here because
    this module's own callers use it — `authored_factory.py` imports this
    name — and the two answer the same rows."""
    return target.query_json(statement)


def _add_columns(
    target: ClickHouseTarget, schema: TableSchema, columns: list[tuple[str, str]]
) -> None:
    """The `ALTER TABLE … ADD COLUMN IF NOT EXISTS` that gives an EXISTING
    table a column it does not have yet.

    WHY this exists: a table this module created earlier may hold fewer
    columns than the canonical shape — `lake.bronze_meta.
    storage_layer_snapshot` was created before this job measured the
    bytes stored on disk, so a deployment that already ran the job holds
    it WITHOUT that column, and the R10 guard demands the EXACT column
    tuple. Dropping the table would throw away every measurement ever
    taken, so the column is ADDED instead: ClickHouse keeps the rows and
    appends the column LAST, which is where the canonical shape puts it,
    so the exact comparison in `_assert_or_create_schema` matches again.

    `IF NOT EXISTS` makes it idempotent: the same statement run twice is
    a no-op. The column name and type are fixed literals of this module
    (never end-user input) and the table name is this module's own
    identifier, so all three are interpolated as identifiers, never as
    string literals."""
    for name, ty in columns:
        _ch_exec(
            target,
            f"ALTER TABLE lake.`{schema.table_name}` "
            f"ADD COLUMN IF NOT EXISTS {name} {ty}",
        )


def _assert_or_create_schema(target: ClickHouseTarget, schema: TableSchema) -> None:
    """R10: `schema` is the single source of truth for this table. If the
    table does not exist yet (a bare compose stack that never applied
    `demo/clickhouse/04_registry.sql`), create it. If it already exists
    (typically because `04_registry.sql` created it by hand), verify its
    ACTUAL columns/engine/sorting key match `schema` exactly and raise
    [`SchemaDriftError`] loudly if not — instead of silently trusting
    whatever `IF NOT EXISTS` left alone.

    The one exception is a column the table is ALLOWED to be missing:
    `schema.additive_columns`. An existing table that predates one of
    them gets it through `ALTER TABLE … ADD COLUMN IF NOT EXISTS` — the
    rows stay, the column is appended last, and the exact comparison
    below then matches. A column that is present with a DIFFERENT type is
    still drift: the ADD never runs for it, and the comparison raises.
    """
    existing_tables = _ch_query_json(
        target,
        "SELECT engine, sorting_key FROM system.tables "
        f"WHERE database = 'lake' AND name = {_sql_string_literal(schema.table_name)}",
    )
    if not existing_tables:
        _ch_exec(target, schema.create_ddl)
        return

    actual_engine = existing_tables[0].get("engine", "")
    actual_sorting_key = existing_tables[0].get("sorting_key", "")
    expected_sorting_key = ", ".join(schema.order_by)
    if actual_engine != schema.engine or actual_sorting_key != expected_sorting_key:
        raise SchemaDriftError(
            f"R10 schema drift: lake.`{schema.table_name}` exists with engine="
            f"{actual_engine!r} sorting_key={actual_sorting_key!r}, but the "
            f"canonical schema (dagster/dispar_orchestrate/bronze_catalog.py) "
            f"expects engine={schema.engine!r} sorting_key={expected_sorting_key!r}. "
            "This table was likely created or altered outside this module "
            "(e.g. a stale demo/clickhouse/04_registry.sql) — reconcile the "
            "two before proceeding; the registry schema now has exactly one "
            "owner and this is that owner refusing to trust a mismatched table."
        )

    columns_statement = (
        "SELECT name, type FROM system.columns "
        f"WHERE database = 'lake' AND table = {_sql_string_literal(schema.table_name)} "
        "ORDER BY position"
    )
    actual_columns = _ch_query_json(target, columns_statement)
    actual_pairs = tuple((c.get("name", ""), c.get("type", "")) for c in actual_columns)
    # The check is on the NAME, not on the (name, type) pair: a column the
    # table already holds under this name is not missing, so no `ADD` is
    # issued for it -- and a different type for that name stays drift,
    # which is what the exact comparison below reports.
    actual_names = {name for name, _type in actual_pairs}
    missing = [column for column in schema.additive_columns if column[0] not in actual_names]
    if missing:
        _add_columns(target, schema, missing)
        # The table changed under this run: read its columns back, so the
        # comparison below is against what the server holds NOW and not
        # against what it held a moment ago.
        actual_columns = _ch_query_json(target, columns_statement)
        actual_pairs = tuple((c.get("name", ""), c.get("type", "")) for c in actual_columns)
    if actual_pairs != schema.columns:
        raise SchemaDriftError(
            f"R10 schema drift: lake.`{schema.table_name}` exists with columns "
            f"{actual_pairs!r}, but the canonical schema "
            f"(dagster/dispar_orchestrate/bronze_catalog.py) expects "
            f"{schema.columns!r}. This table was likely created or altered "
            "outside this module (e.g. a stale demo/clickhouse/04_registry.sql) "
            "— reconcile the two before proceeding; the registry schema now "
            "has exactly one owner and this is that owner refusing to trust "
            "a mismatched table."
        )


def _assert_or_create_all(target: ClickHouseTarget, schemas: tuple[TableSchema, ...]) -> None:
    _ch_exec(target, "CREATE DATABASE IF NOT EXISTS lake")
    for schema in schemas:
        _assert_or_create_schema(target, schema)


def _sql_string_literal(value: str) -> str:
    """Minimal single-quote escaping for a `ClickHouse` string literal.
    Every value this module inserts is either a fixed literal or a
    server-controlled table/slug name (never end-user input), so this is
    deliberately simple rather than a general-purpose SQL escaper."""
    return "'" + value.replace("\\", "\\\\").replace("'", "\\'") + "'"


def _assert_slug_is_free(target: ClickHouseTarget, slug: str) -> None:
    """DATA-40 D2: refuse to write a slug the SECONDARY registry holds.

    The secondary registry (`lake.bronze_meta_sec.*`) is the older,
    hand-filled one; the product's own writer (`register_bronze_table`)
    only ever writes `lake.bronze_meta.*`. A slug in both registries is one
    dataset with two answers: the console's list showed a column count that
    varied between runs, and its detail page counted both registries'
    columns (DATA-40 §0). This check therefore runs BEFORE the first insert
    and refuses the whole registration.

    `FINAL` for the reason the reads use it: the registry is a
    `ReplacingMergeTree ORDER BY slug` that a re-run writes again, and
    `ClickHouse` merges the copies only in the background — without it a
    slug the secondary registry holds could slip through until the merge.

    The slug is bound through `_sql_string_literal`, like every other value
    this module sends; it is a server-controlled dataset name, never
    end-user input.
    """
    rows = _ch_query_json(
        target,
        "SELECT slug FROM lake.`bronze_meta_sec.dataset_catalog` FINAL "
        f"WHERE slug = {_sql_string_literal(slug)}",
    )
    if not rows:
        return
    raise SlugConflictError(
        f"DATA-40: the slug {slug!r} is already registered in "
        "lake.`bronze_meta_sec.dataset_catalog` — a secondary dataset already "
        "uses it. One slug names one dataset, so nothing was registered in "
        "lake.`bronze_meta.dataset_catalog`; this load needs another table "
        "name."
    )


def register_bronze_table(
    *,
    slug: str,
    title: str,
    description: str,
    bronze_table_name: str,
    row_count: int,
    author: str = "dagster",
    columns: list[tuple[str, str, str]] | None = None,
    target: ClickHouseTarget | None = None,
) -> None:
    """Upsert one Bronze dataset into the console catalog registry.

    `ReplacingMergeTree ORDER BY slug` (`dataset_catalog`/`dataset_sync`)
    means a re-run for the same `slug` after a later ingest (more rows)
    is a genuine upsert once ClickHouse merges parts, matching the
    existing tables' own replace semantics — not something this module
    invents.

    DATA-40 D2: a slug the SECONDARY registry (`lake.bronze_meta_sec.*`)
    holds is refused with [`SlugConflictError`] and nothing is inserted —
    one slug names one dataset. The check runs after the schema bootstrap
    (the secondary table has to exist before it can be read) and before the
    first insert, so a refused write leaves the primary registry untouched.
    """
    ch = target or ClickHouseTarget.from_env()
    _assert_or_create_all(ch, EXPECTED_SCHEMAS)
    _assert_slug_is_free(ch, slug)

    updated_at = _utc_now_iso()
    catalog_values = (
        f"({_sql_string_literal(slug)}, {_sql_string_literal(title)}, "
        f"{_sql_string_literal(description)}, 'primer', "
        f"{_sql_string_literal(updated_at)}, {_sql_string_literal(bronze_table_name)})"
    )
    _ch_exec(
        ch,
        "INSERT INTO lake.`bronze_meta.dataset_catalog` "
        "(slug, title, description, tier, updated_at, table_name) VALUES "
        + catalog_values,
    )

    sync_values = (
        f"({_sql_string_literal(slug)}, {_sql_string_literal(title)}, "
        f"{_sql_string_literal(description)}, {_sql_string_literal(bronze_table_name)}, "
        f"{row_count}, {_sql_string_literal(author)}, 'harian', '', '')"
    )
    _ch_exec(
        ch,
        "INSERT INTO lake.`bronze_meta.dataset_sync` "
        "(slug, title, description, table_name, total, author, frekuensi, satuan, klasifikasi) "
        "VALUES " + sync_values,
    )

    if columns:
        col_values = ", ".join(
            f"({_sql_string_literal(slug)}, {_sql_string_literal(name)}, "
            f"{_sql_string_literal(dtype)}, {_sql_string_literal(desc)})"
            for name, dtype, desc in columns
        )
        _ch_exec(
            ch,
            "INSERT INTO lake.`bronze_meta.dataset_column` "
            "(slug, key_asli, tipe, deskripsi) VALUES " + col_values,
        )


# ── Per-verb maintenance outcomes (WS2 §4 rework) ───────────────────────
#
# `_MAINTENANCE_RUN_SCHEMA` above and `record_maintenance_run` are left
# byte-identical by this rework, deliberately: `_assert_or_create_schema`'s
# R10 guard has no additive path — for an EXISTING table it requires the
# exact `(name, type)` column tuple to match, and raises `SchemaDriftError`
# otherwise — so adding columns to that already-deployed table would raise
# schema drift on every deployment's next scheduled run (the demo
# included) and stop maintenance entirely. Per-verb outcomes
# (`expire_snapshots`/`optimize`, whether they ran, were refused, skipped,
# or failed) go into this NEW table instead, which no existing deployment
# has yet, so `_assert_or_create_schema`'s "table does not exist yet"
# branch (create fresh) is always the one that fires.
_MAINTENANCE_VERB_RUN_SCHEMA = TableSchema(
    table_name="bronze_meta.maintenance_verb_run",
    columns=(
        ("table_name", "String"),
        ("run_at", "String"),
        ("verb", "String"),
        ("engine", "String"),
        ("outcome", "String"),
        ("detail", "String"),
    ),
    engine="ReplacingMergeTree",
    order_by=("table_name", "run_at", "verb"),
)


def latest_maintenance_run_at(target: ClickHouseTarget, table_name: str) -> str | None:
    """The most recent `run_at` `record_maintenance_run` wrote for
    `table_name` (`bronze_meta.maintenance_run.run_at`'s own
    `_utc_now_iso` string shape), or `None` if this table has never had a
    maintenance run recorded — including `bronze_meta.maintenance_run`
    not existing yet, the very first run on a fresh deployment.
    `maintenance.py`'s per-table schedule cadence gate treats `None` as
    "never run before", which always allows a run.
    """
    try:
        rows = _ch_query_json(
            target,
            "SELECT max(run_at) AS run_at FROM lake.`bronze_meta.maintenance_run` "
            f"WHERE table_name = {_sql_string_literal(table_name)}",
        )
    except requests.RequestException:
        # Most commonly `bronze_meta.maintenance_run` not existing yet (no
        # run has ever been recorded) or ClickHouse being unreachable —
        # both mean "no known last run", which the cadence gate treats
        # the same as "never run before" (always allowed), never a raise.
        return None
    if not rows:
        return None
    value = rows[0].get("run_at")
    return value or None


def record_maintenance_verb_run(
    *,
    table_name: str,
    run_at: str,
    verb_runs: list[dict[str, str]],
    target: "ClickHouseTarget | None" = None,
) -> None:
    """Records this run's per-verb outcomes for `table_name` into the NEW
    `lake.bronze_meta.maintenance_verb_run` table (see the section comment
    above for why this is a new table rather than new columns on
    `_MAINTENANCE_RUN_SCHEMA`), via the same `_assert_or_create_all` R10
    path every other table in this module goes through.

    `verb_runs` is a list of
    `{"verb": ..., "engine": ..., "outcome": ..., "detail": ...}` dicts,
    `outcome` one of `applied`, `refused`, `skipped` or `failed`. Does
    nothing (no `INSERT`, no schema check) when `verb_runs` is empty — a
    table with no configured policy has nothing to record here.
    """
    if not verb_runs:
        return
    ch = target or ClickHouseTarget.from_env()
    _assert_or_create_all(ch, (_MAINTENANCE_VERB_RUN_SCHEMA,))

    values = ", ".join(
        f"({_sql_string_literal(table_name)}, {_sql_string_literal(run_at)}, "
        f"{_sql_string_literal(v['verb'])}, {_sql_string_literal(v['engine'])}, "
        f"{_sql_string_literal(v['outcome'])}, {_sql_string_literal(v['detail'])})"
        for v in verb_runs
    )
    _ch_exec(
        ch,
        "INSERT INTO lake.`bronze_meta.maintenance_verb_run` "
        "(table_name, run_at, verb, engine, outcome, detail) VALUES " + values,
    )


# ── P6: bucket capacity snapshot ────────────────────────────────────────
#
# `_CAPACITY_SNAPSHOT_SCHEMA` is a NEW table (`capacity_snapshot.py`'s
# daily bucket-size job), so — like `_MAINTENANCE_RUN_SCHEMA` and
# `_MAINTENANCE_VERB_RUN_SCHEMA` above — it always takes
# `_assert_or_create_schema`'s "table does not exist yet" branch (create
# fresh) on every deployment, never the additive path that does not
# exist. `TableSchema.create_ddl` always emits `lake.\`{table_name}\``,
# so `table_name` is one identifier that may contain a dot, always
# inside `lake` — `bronze_meta.capacity_snapshot`, following the same
# convention as `bronze_meta.maintenance_run` above, not a separate
# `console` database (which `_assert_or_create_all` never creates).
# `clickhouse_bytes_on_disk` is deliberately not a column here:
# `GET /api/lakehouse/capacity` reads ClickHouse's own `system.parts`
# live, so this table stores only the numbers it is the sole source
# for.
_CAPACITY_SNAPSHOT_SCHEMA = TableSchema(
    table_name="bronze_meta.capacity_snapshot",
    columns=(
        ("measured_at", "DateTime64(3, 'UTC')"),
        ("bucket_name", "String"),
        ("bytes", "UInt64"),
        ("objects", "UInt64"),
    ),
    engine="ReplacingMergeTree",
    order_by=("bucket_name", "measured_at"),
)


def _utc_now_ch_timestamp() -> str:
    """A `DateTime64(3, 'UTC')`-parseable literal with millisecond
    precision, e.g. `2026-09-13 12:34:56.789` — no explicit zone suffix,
    because the column's own declared type already fixes it to UTC."""
    from datetime import datetime, timezone

    now = datetime.now(timezone.utc)
    return now.strftime("%Y-%m-%d %H:%M:%S.") + f"{now.microsecond // 1000:03d}"


def record_capacity_snapshot(
    *,
    bucket_name: str,
    bytes_: int,
    objects: int,
    target: "ClickHouseTarget | None" = None,
) -> None:
    """Insert one row into `lake.bronze_meta.capacity_snapshot`
    (`_CAPACITY_SNAPSHOT_SCHEMA` above), via the same `_assert_or_create_all`
    R10 path every other table in this module goes through — the writer
    lives beside its schema and its sibling recorders
    (`record_maintenance_run`, `record_maintenance_verb_run`) so the
    registry schema keeps exactly one owner for both its definition and
    its write.

    One row per run — `ReplacingMergeTree ORDER BY (bucket_name,
    measured_at)` means two rows in the same millisecond for the same
    bucket would collide, which cannot happen for a job invoked at most
    once a day. Called from `capacity_snapshot.py`'s daily bucket-size job.
    """
    ch = target or ClickHouseTarget.from_env()
    _assert_or_create_all(ch, (_CAPACITY_SNAPSHOT_SCHEMA,))
    values = (
        f"({_sql_string_literal(_utc_now_ch_timestamp())}, "
        f"{_sql_string_literal(bucket_name)}, {int(bytes_)}, {int(objects)})"
    )
    _ch_exec(
        ch,
        "INSERT INTO lake.`bronze_meta.capacity_snapshot` "
        "(measured_at, bucket_name, bytes, objects) VALUES " + values,
    )


def _utc_now_iso() -> str:
    from datetime import datetime, timezone

    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


# ── P4: maintenance-run metrics ─────────────────────────────────────────
#
# `lake.bronze_meta.maintenance_run` is a NEW table, introduced by P4's
# maintenance job (`dispar_orchestrate/maintenance.py`). It is NOT mirrored
# into `demo/clickhouse/04_registry.sql` — that file is out of scope for
# this build to edit — so this table has always had exactly one owner:
# `_MAINTENANCE_RUN_SCHEMA` above. It goes through the same R10
# `_assert_or_create_schema` path as the other three tables purely for
# consistency (and so a future manual/production copy of this table would
# also be caught if it ever drifts), not because a drift is currently
# possible here. A production deployment that applies
# `demo/clickhouse/*.sql` by hand and never runs this Dagster job will not
# have this table until either (a) the maintenance job runs once (creating
# it fresh, same as the other three tables' bootstrap story for a bare
# compose stack), or (b) a follow-up change ports this schema into
# `04_registry.sql` for production parity — noted here explicitly so it is
# a tracked gap, not a silent one.


def record_maintenance_run(
    *,
    table_name: str,
    dry_run_metrics: dict,
    applied_metrics: dict,
    skipped_verbs: list[str],
    snapshot_growth: dict | None = None,
    target: "ClickHouseTarget | None" = None,
) -> None:
    """Upsert one maintenance run's dry-run + applied metrics into
    `lake.bronze_meta.maintenance_run` — the SAME registry mechanism
    (`lake.bronze_meta.*` via plain `INSERT`, read by
    `lakehouse-api::routes::governance::maintenance`) that
    `register_bronze_table` already uses for the dataset catalog, per the
    task brief's "reuse that mechanism; do not invent a parallel one."

    `snapshot_growth` is `maintenance.py::measure_snapshot_growth`'s output
    shape (`{"measured": bool, "snapshot_count": int,
    "metadata_log_count": int}`) — optional and defaulting to "not
    measured" so any OTHER future caller of this function does not have to
    know about the snapshot-growth gap-tracking columns to keep working.
    """
    ch = target or ClickHouseTarget.from_env()
    _assert_or_create_all(ch, (_MAINTENANCE_RUN_SCHEMA,))

    growth = snapshot_growth or {}
    run_at = _utc_now_iso()
    values = (
        f"({_sql_string_literal(table_name)}, {_sql_string_literal(run_at)}, "
        f"{int(dry_run_metrics.get('deleted_data_files_count', 0))}, "
        f"{int(dry_run_metrics.get('deleted_manifest_files_count', 0))}, "
        f"{int(dry_run_metrics.get('deleted_manifest_lists_count', 0))}, "
        f"{int(applied_metrics.get('deleted_data_files_count', 0))}, "
        f"{int(applied_metrics.get('deleted_manifest_files_count', 0))}, "
        f"{int(applied_metrics.get('deleted_manifest_lists_count', 0))}, "
        f"{_sql_string_literal('; '.join(skipped_verbs))}, "
        f"{int(growth.get('snapshot_count', 0))}, "
        f"{int(growth.get('metadata_log_count', 0))}, "
        f"{1 if growth.get('measured') else 0})"
    )
    _ch_exec(
        ch,
        "INSERT INTO lake.`bronze_meta.maintenance_run` "
        "(table_name, run_at, dry_run_deleted_data_files, "
        "dry_run_deleted_manifest_files, dry_run_deleted_manifest_lists, "
        "applied_deleted_data_files, applied_deleted_manifest_files, "
        "applied_deleted_manifest_lists, skipped_verbs, "
        "bronze_snapshot_count, bronze_metadata_log_count, "
        "snapshot_growth_measured) VALUES " + values,
    )


# ── Ingest-run outcomes (WS3 plan review Z2, Z9) ────────────────────────
#
# `lake.bronze_meta.ingest_run` is a NEW table, introduced for
# `ingest_factory.py`'s per-connector ingest jobs. Same story as
# `_MAINTENANCE_RUN_SCHEMA` above: not
# mirrored into `demo/clickhouse/04_registry.sql` (out of scope for this
# build to edit), so this table has exactly one owner, `_INGEST_RUN_SCHEMA`
# below -- deliberately its OWN one-element tuple passed to
# `_assert_or_create_all`, the same pattern `record_maintenance_run` uses,
# NOT folded into the top-level `EXPECTED_SCHEMAS` tuple (that tuple holds
# only the three `dataset_catalog`/`dataset_sync`/`dataset_column`
# registry tables `register_bronze_table` writes; the grand plan's "via
# `EXPECTED_SCHEMAS`" names the single-canonical-schema-per-table
# MECHANISM `_assert_or_create_schema` enforces, not a literal shared
# tuple every writer must append to).
_INGEST_RUN_SCHEMA = TableSchema(
    table_name="bronze_meta.ingest_run",
    columns=(
        ("connector_id", "String"),
        ("job", "String"),
        ("object", "String"),
        ("rows", "Nullable(UInt64)"),  # WS3 plan review Z9: NULL means "not measured", never a fabricated 0
        ("started_at", "String"),
        ("ended_at", "String"),
        ("status", "String"),
        ("error", "String"),
    ),
    engine="ReplacingMergeTree",
    order_by=("connector_id", "job", "started_at"),
)


def record_ingest_run(
    *,
    connector_id: str,
    job: str,
    object_name: str,
    rows: int | None,
    started_at: str,
    ended_at: str,
    status: str,
    error: str = "",
    target: "ClickHouseTarget | None" = None,
) -> None:
    """Upsert one ingest run's outcome into `lake.bronze_meta.ingest_run`
    -- the SAME `_assert_or_create_schema` R10 pattern
    `record_maintenance_run` (`:377-425` at the time of this task's plan)
    uses for `_MAINTENANCE_RUN_SCHEMA`, not the top-level
    `EXPECTED_SCHEMAS` tuple (see this section's header comment).

    `rows=None` (WS3 plan review Z9) writes SQL `NULL` -- the real row
    count comes from `adapters/sink.py`'s
    `pipeline.last_trace.last_normalize_info.row_counts` (dlt's own
    normalize metrics), which is genuinely absent for an outcome where no
    load was attempted at all (e.g. an SSRF-blocked or
    unsupported-column-type rejection before `dlt` ever ran) -- recording
    `0` there would claim "zero rows loaded," a specific, false,
    measured-sounding number AGENTS.md's "never fabricate" rule (principle
    2) forbids. `NULL` says "not measured," which is what actually
    happened.
    """
    ch = target or ClickHouseTarget.from_env()
    _assert_or_create_all(ch, (_INGEST_RUN_SCHEMA,))
    rows_literal = "NULL" if rows is None else str(int(rows))
    values = (
        f"({_sql_string_literal(connector_id)}, {_sql_string_literal(job)}, "
        f"{_sql_string_literal(object_name)}, {rows_literal}, "
        f"{_sql_string_literal(started_at)}, {_sql_string_literal(ended_at)}, "
        f"{_sql_string_literal(status)}, {_sql_string_literal(error)})"
    )
    _ch_exec(
        ch,
        "INSERT INTO lake.`bronze_meta.ingest_run` "
        "(connector_id, job, object, rows, started_at, ended_at, status, error) "
        "VALUES " + values,
    )


# ── Kafka micro-batch offset tracking ────────────────────────────────────
#
# `lake.bronze_meta.ingest_offset` is a NEW table, introduced for
# `adapters/kafka.py`'s scheduled micro-batch job. It is CURRENT POSITION
# ONLY -- one row per (connector_id, topic, partition_id), overwritten on
# every commit -- never a history log (`connector_probe_result` is where
# history is kept; conflating the two would let an ever-growing offset
# table masquerade as an audit log it was never designed to be). Not
# mirrored into `demo/clickhouse/04_registry.sql`
# (out of scope for this build to edit), so this table has exactly one
# owner: `_INGEST_OFFSET_SCHEMA` below -- its own one-element tuple passed
# to `_assert_or_create_all`, the same pattern `_INGEST_RUN_SCHEMA` and
# `_MAINTENANCE_RUN_SCHEMA` use.
#
# `ReplacingMergeTree ORDER BY (connector_id, topic, partition_id)` gives
# the "current position" read (`last_committed_offset`, `FINAL`) an
# upsert's semantics the same way `dataset_catalog`/`dataset_sync` already
# rely on elsewhere in this module -- a plain `INSERT` per commit, not a
# literal `ON CONFLICT ... DO UPDATE` (ClickHouse has no such clause);
# the row for a given (connector_id, topic, partition_id) that survives a
# background merge is the one `FINAL` returns.
#
# SRC-58: it is read by `ingest_factory._resume_lost_group_offsets`, only when the
# broker has lost the consumer group's offset, and only for the same group and
# the same topic incarnation (`group_id`, `topic_id`). Because the key has no
# group, a record of another group is overwritten by the next commit: a group ID
# that is put back after another group loaded does not resume.
_INGEST_OFFSET_SCHEMA = TableSchema(
    table_name="bronze_meta.ingest_offset",
    columns=(
        ("connector_id", "String"),
        ("topic", "String"),
        ("partition_id", "Int32"),
        ("committed_offset", "Int64"),
        ("committed_at", "String"),
        # SRC-58: which consumer group and which incarnation of the topic the
        # offset was committed for. Appended last, so a table that predates
        # them gets them through `additive_columns` and keeps its rows (empty
        # string there: "not known", which a read treats as a match).
        ("group_id", "String"),
        ("topic_id", "String"),
    ),
    engine="ReplacingMergeTree",
    order_by=("connector_id", "topic", "partition_id"),
    additive_columns=(("group_id", "String"), ("topic_id", "String")),
)


def record_ingest_offset(
    connector_id: str,
    topic: str,
    partition_id: int,
    committed_offset: int,
    *,
    group_id: str = "",
    topic_id: str = "",
    target: "ClickHouseTarget | None" = None,
) -> None:
    """Upsert the CURRENT committed offset for one (connector, topic,
    partition) into `lake.bronze_meta.ingest_offset` -- called by
    `ingest_factory.py::run_kafka_stream_batch` ONLY after
    `adapters.sink.load_via_sink` has already succeeded for the batch this
    offset belongs to -- never before the sink write, so a crash between
    consume and write is retried from the last COMMITTED offset,
    at-least-once, on the next scheduled run.

    A fresh `KafkaConsumer` is constructed per scheduled run (this
    deployment runs no long-lived consumer process), so this table is this
    build's durable record of "where the last successful run left off".
    SRC-58: it is also what a run falls back on when the BROKER has lost the
    group's offset (`last_committed_offset`), so it records which
    `group_id` and which `topic_id` the offset belongs to: an offset of
    another group, or of a topic that was deleted and made again, must not
    be resumed from.
    """
    ch = target or ClickHouseTarget.from_env()
    _assert_or_create_all(ch, (_INGEST_OFFSET_SCHEMA,))
    values = (
        f"({_sql_string_literal(connector_id)}, {_sql_string_literal(topic)}, "
        f"{int(partition_id)}, {int(committed_offset)}, {_sql_string_literal(_utc_now_iso())}, "
        f"{_sql_string_literal(group_id)}, {_sql_string_literal(topic_id)})"
    )
    _ch_exec(
        ch,
        "INSERT INTO lake.`bronze_meta.ingest_offset` "
        "(connector_id, topic, partition_id, committed_offset, committed_at, group_id, topic_id) VALUES "
        + values,
    )


def _same_when_known(stored: str, current: str) -> bool:
    """An empty value is "not known" (a row written before SRC-58, or a broker
    that gives no topic ID) and matches: refusing to resume then would read
    the whole topic again, which is the bug."""
    return stored == "" or current == "" or stored == current


def last_committed_offset(
    target: ClickHouseTarget,
    connector_id: str,
    topic: str,
    partition_id: int,
    *,
    group_id: str,
    topic_id: str = "",
) -> int | None:
    """The last offset `record_ingest_offset` committed for this
    (connector, topic, partition) FOR THIS `group_id` and `topic_id`, or
    `None` when there is nothing to resume from: no row, or a row of another
    group or of another incarnation of the topic. `FINAL` reads the
    post-merge current row for this key, matching the table's own "current
    position only" contract (see the section header above).

    SRC-58: this no longer turns a failed read into `None`. `None` here
    makes the caller start the topic from its beginning, so "ClickHouse did
    not answer" must not look like "first run". The schema is ensured first
    (`_assert_or_create_all` creates the table, or adds the SRC-58 columns to
    an older one), which is why a missing table needs no error sniffing.

    # Errors

    Whatever `_assert_or_create_all` and the query raise
    (`requests.RequestException`, `SchemaDriftError`): the caller fails the
    run.
    """
    _assert_or_create_all(target, (_INGEST_OFFSET_SCHEMA,))
    rows = _ch_query_json(
        target,
        "SELECT committed_offset, group_id, topic_id FROM lake.`bronze_meta.ingest_offset` FINAL "
        f"WHERE connector_id = {_sql_string_literal(connector_id)} "
        f"AND topic = {_sql_string_literal(topic)} "
        f"AND partition_id = {int(partition_id)}",
    )
    if not rows:
        return None
    row = rows[0]
    if not _same_when_known(str(row.get("group_id") or ""), group_id):
        return None
    if not _same_when_known(str(row.get("topic_id") or ""), topic_id):
        return None
    value = row.get("committed_offset")
    return int(value) if value is not None else None


# ── Loaded files of a folder object (`SRC-78`) ───────────────────────────
#
# `lake.bronze_meta.file_manifest` is which files of a folder have been loaded
# into which Bronze table, for the `new_files` load mode (`SRC-78` D6). Like
# `ingest_offset`, it is CURRENT STATE (one row per connector, target and file)
# with one owner, `_FILE_MANIFEST_SCHEMA`, in its own tuple and not in
# `EXPECTED_SCHEMAS`.
#
# A row is written only AFTER the file's rows are committed, so a run that dies
# between the two loads the file again (at-least-once, as for Kafka offsets).
# Losing a row can only repeat a load; a row that outlives its table's rows
# would skip a file, so every load that rewrites or empties the table removes
# the target's rows first (`clear_file_manifest`).
#
# `file` comes from the source (an object key or a remote path), so unlike most
# values this module writes it is not server-controlled. `_sql_string_literal`
# escapes backslashes and quotes, which is all a `ClickHouse` string literal
# needs, so it is safe for any name.
_FILE_MANIFEST_SCHEMA = TableSchema(
    table_name="bronze_meta.file_manifest",
    columns=(
        ("connector_id", "String"),
        ("target", "String"),
        ("file", "String"),
        ("fingerprint", "String"),
        ("size", "UInt64"),
        ("rows", "Nullable(UInt64)"),  # NULL means "not measured", as for `ingest_run`
        ("run_id", "String"),
        ("loaded_at", "String"),
    ),
    engine="ReplacingMergeTree",
    order_by=("connector_id", "target", "file"),
)


def record_loaded_file(
    *,
    connector_id: str,
    target_table: str,
    file: str,
    fingerprint: str,
    size: int,
    rows: int | None,
    run_id: str = "",
    target: "ClickHouseTarget | None" = None,
) -> None:
    """Upsert that `file`, as `fingerprint`, is in `target_table`. Call it only
    AFTER the file's rows are committed (see the section header)."""
    ch = target or ClickHouseTarget.from_env()
    _assert_or_create_all(ch, (_FILE_MANIFEST_SCHEMA,))
    rows_literal = "NULL" if rows is None else str(int(rows))
    values = (
        f"({_sql_string_literal(connector_id)}, {_sql_string_literal(target_table)}, "
        f"{_sql_string_literal(file)}, {_sql_string_literal(fingerprint)}, {int(size)}, "
        f"{rows_literal}, {_sql_string_literal(run_id)}, {_sql_string_literal(_utc_now_iso())})"
    )
    _ch_exec(
        ch,
        "INSERT INTO lake.`bronze_meta.file_manifest` "
        "(connector_id, target, file, fingerprint, size, rows, run_id, loaded_at) VALUES " + values,
    )


def loaded_files(
    connector_id: str, target_table: str, *, target: "ClickHouseTarget | None" = None
) -> dict[str, str]:
    """`{file: fingerprint}` of what is loaded into `target_table`. A failed read
    raises: an empty answer here means "load everything", so "`ClickHouse` did
    not answer" must not look like it.

    # Errors

    Whatever `_assert_or_create_all` and the query raise."""
    ch = target or ClickHouseTarget.from_env()
    _assert_or_create_all(ch, (_FILE_MANIFEST_SCHEMA,))
    rows = _ch_query_json(
        ch,
        "SELECT file, fingerprint FROM lake.`bronze_meta.file_manifest` FINAL "
        f"WHERE connector_id = {_sql_string_literal(connector_id)} "
        f"AND target = {_sql_string_literal(target_table)}",
    )
    return {str(row["file"]): str(row["fingerprint"]) for row in rows}


def clear_file_manifest(
    connector_id: str, target_table: str, *, target: "ClickHouseTarget | None" = None
) -> None:
    """Forget what was loaded into `target_table`, before the table is rewritten
    or emptied (`SRC-78` D6): the next `new_files` run then loads every file.

    # Errors

    Whatever `_assert_or_create_all` and the delete raise."""
    ch = target or ClickHouseTarget.from_env()
    _assert_or_create_all(ch, (_FILE_MANIFEST_SCHEMA,))
    _ch_exec(
        ch,
        "DELETE FROM lake.`bronze_meta.file_manifest` "
        f"WHERE connector_id = {_sql_string_literal(connector_id)} "
        f"AND target = {_sql_string_literal(target_table)}",
    )


# ── Storage per layer (OPS-8 part C) ─────────────────────────────────────
#
# `_STORAGE_LAYER_SNAPSHOT_SCHEMA` is the table
# (`storage_snapshot.py`'s daily per-layer size job) writes, and it is
# deliberately NOT folded into the top-level `EXPECTED_SCHEMAS` tuple:
# that tuple holds only the registry tables `register_bronze_table`
# writes, and the ingest-run section's header says the same about
# `_INGEST_RUN_SCHEMA`. The single-canonical-schema-per-table MECHANISM
# `_assert_or_create_schema` enforces is what this table uses; the shared
# tuple is not where every writer must append.
#
# `layer` is the layer's own name (`bronze`, `gold`, `silver`, `serving`)
# and not a namespace: `silver` and `serving` are ClickHouse databases,
# not Iceberg namespaces, so a column named `namespace` would name
# something that does not exist for half of the rows.
#
# `total_bytes` is the CURRENT data (the sum of the current snapshot's
# `total-files-size` over the measured tables) and `stored_bytes` is what
# the OBJECT STORE holds under those tables' own locations: a location
# also holds the older snapshots' data files, the metadata and the orphan
# files, so the second number is the bigger one. They are two columns
# because they are two facts; one column would have to keep one of them
# and lose the other.
#
# `ReplacingMergeTree ORDER BY (layer, day)` gives the read
# (`GET /api/usage/storage`, `FINAL`) an upsert's semantics: a job that
# runs twice on the same day leaves one row per layer for that day.
_STORAGE_LAYER_SNAPSHOT_SCHEMA = TableSchema(
    table_name="bronze_meta.storage_layer_snapshot",
    columns=(
        ("day", "Date"),
        ("layer", "String"),
        ("table_count", "UInt32"),
        ("total_bytes", "UInt64"),
        # How many of this layer's tables could NOT be measured. A layer
        # with a skipped table is not a layer of zero bytes: its own
        # `total_bytes` holds only the tables that were measured, and
        # `skipped_reason` says why the rest are missing.
        ("tables_skipped", "UInt32"),
        ("skipped_reason", "String"),
        ("measured_at", "DateTime64(3, 'UTC')"),
        # The bytes the object store holds under the measured tables' own
        # locations. `NULL` for a ClickHouse layer: those bytes sit on the
        # ClickHouse server's own disk, not in the warehouse bucket, and
        # `NULL` says "not measured here" where a zero would say "this
        # layer holds no bytes".
        ("stored_bytes", "Nullable(UInt64)"),
    ),
    engine="ReplacingMergeTree",
    order_by=("layer", "day"),
    # The table this job created BEFORE it measured the bytes stored on
    # disk already holds the seven columns above and nothing else, and
    # `_assert_or_create_schema` demands the exact tuple. The additive
    # path gives that existing table the new column with `ALTER TABLE …
    # ADD COLUMN IF NOT EXISTS`: the rows stay, the column is appended
    # LAST -- which is where the canonical shape above puts it, so the
    # exact comparison matches again. A deployment that never ran the job
    # has no table at all, and the table is created from the shape above,
    # column included.
    additive_columns=(("stored_bytes", "Nullable(UInt64)"),),
)


@dataclass(frozen=True)
class StorageLayerRow:
    """One layer's measured size for one day -- the shape both
    `storage_snapshot.py`'s measurement and this module's writer speak.

    `total_bytes` holds the CURRENT data of the tables that were
    measured and `stored_bytes` the bytes the object store holds under
    their locations; neither is ever a fabricated 0 for a table that
    could not be read: `tables_skipped` says how many tables are missing
    from those totals, and `skipped_reason` says why.

    `stored_bytes` is `None` for a layer whose bytes are not in the
    object store (a ClickHouse layer): that is "not measured here", not
    "the layer holds zero bytes".
    """

    layer: str
    table_count: int
    total_bytes: int
    tables_skipped: int
    skipped_reason: str
    stored_bytes: int | None = None


def _stored_bytes_literal(value: int | None) -> str:
    """The `stored_bytes` column's value: the number, or SQL `NULL`.

    `NULL` is not a fabricated zero: it says "this layer's bytes are not
    in the object store" (a ClickHouse layer's bytes sit on the
    ClickHouse server's own disk), which is a different fact from "this
    layer holds zero bytes"."""
    return "NULL" if value is None else str(int(value))


def record_storage_layer_snapshot(
    *,
    day: str,
    rows: list[StorageLayerRow],
    target: "ClickHouseTarget | None" = None,
) -> None:
    """Insert one row per layer for `day` into
    `lake.bronze_meta.storage_layer_snapshot` (`_STORAGE_LAYER_SNAPSHOT_SCHEMA`
    above), via the same `_assert_or_create_all` R10 path every other
    table in this module goes through -- the writer lives beside its
    schema, as `record_capacity_snapshot` and `record_ingest_run` do.
    That path also gives an existing table the `stored_bytes` column it
    is missing (see the schema's `additive_columns`).

    One statement for the whole day: the rows are one measurement of one
    day, and a partial write would leave a day's layers disagreeing with
    each other.
    """
    if not rows:
        return
    ch = target or ClickHouseTarget.from_env()
    _assert_or_create_all(ch, (_STORAGE_LAYER_SNAPSHOT_SCHEMA,))
    measured_at = _utc_now_ch_timestamp()
    values = ", ".join(
        f"({_sql_string_literal(day)}, {_sql_string_literal(row.layer)}, "
        f"{int(row.table_count)}, {int(row.total_bytes)}, "
        f"{int(row.tables_skipped)}, {_sql_string_literal(row.skipped_reason)}, "
        f"{_sql_string_literal(measured_at)}, "
        f"{_stored_bytes_literal(row.stored_bytes)})"
        for row in rows
    )
    _ch_exec(
        ch,
        "INSERT INTO lake.`bronze_meta.storage_layer_snapshot` "
        "(day, layer, table_count, total_bytes, tables_skipped, skipped_reason, "
        "measured_at, stored_bytes) VALUES " + values,
    )
