"""Self-healing Bronze catalog reconciliation (DATA-68, Track B PR B3 —
LH-GOV-6-04 / LH-EXTRA-14).

# Why this module exists

A Bronze Iceberg table can exist in Lakekeeper without a corresponding row in
ClickHouse's console registry (`lake.bronze_meta.dataset_catalog` /
`dataset_sync` / `dataset_column`):

- an upload load (`file_ingest.py`) or connector ingest (`ingest_factory.py`)
  succeeded in writing the Iceberg table, then failed during registration
  (`NOT_REGISTERED`), leaving the data queryable in Lakekeeper but invisible
  in the console Catalog;
- ClickHouse was restored from an older backup taken before recent Bronze
  tables were ingested, so Lakekeeper holds tables whose `bronze_meta` rows
  were rolled back; or
- a transient ClickHouse or network blip interrupted registration after the
  Iceberg commit already landed.

This module reconciles Lakekeeper's `bronze` namespace against ClickHouse's
`lake.bronze_meta.dataset_catalog` registry. Any Bronze table present in
Lakekeeper that is missing from `bronze_meta.dataset_catalog` is registered
through `connector_catalog.register_loaded_table`, producing the exact same
slug, column, and sync rows as a normal upload or connector load.

# What this module deliberately does NOT do

- **Never overwrites existing curated metadata.** A table that already has a
  row in `lake.bronze_meta.dataset_catalog` (matched by `table_name` OR by
  its derived `slug`) is left completely untouched so hand-curated titles,
  descriptions, and classifications survive reconciliation.
- **Never hijacks secondary-registry slugs (DATA-40).** Slugs held by
  `lake.bronze_meta_sec.dataset_catalog` belong to the secondary registry;
  reconciliation checks `bronze_meta_sec` and records a clean skip rather
  than colliding with it.
- **Never creates or alters registry tables itself (R10).**
  `bronze_catalog.EXPECTED_SCHEMAS` remains the single schema owner; actual
  writes delegate to `connector_catalog.register_loaded_table` ->
  `bronze_catalog.register_bronze_table`.
- **Never runs an unqualified row count against a Bronze Iceberg table
  (R11).** Schema columns are read directly from Lakekeeper's Iceberg REST
  table metadata document, and row counts are delegated to
  `register_loaded_table`, which always filters with `WHERE 1`.

# Failure posture

- Configuration, authentication, Lakekeeper catalog reachability, ClickHouse
  reachability, or R10 `SchemaDriftError` failures raise `dagster.Failure`
  with `allow_retries=False` and an actionable message naming the `.env`
  variables to check (fail closed).
- Per-table failures (unreadable Lakekeeper metadata for one table, invalid
  identifier, `SlugConflictError`, or a ClickHouse write error on one table)
  are caught, logged, and recorded in `skipped` with a clear reason so the
  remaining missing tables still heal.
"""

from __future__ import annotations

import hashlib
import os
from collections.abc import Callable
from dataclasses import dataclass
from typing import Any

import requests
from dagster import (
    DefaultScheduleStatus,
    DefaultSensorStatus,
    Failure,
    RunRequest,
    ScheduleDefinition,
    SkipReason,
    job,
    op,
    sensor,
)

from dispar_orchestrate import maintenance
from dispar_orchestrate.bronze_catalog import (
    ClickHouseTarget,
    SchemaDriftError,
    SlugConflictError,
)
from dispar_orchestrate.connector_catalog import (
    is_plain_table_name,
    register_loaded_table,
)
from dispar_orchestrate.ingest_factory import job_tags
from dispar_orchestrate.op_metadata import DEFAULT_RETRY_POLICY, source_metadata

# Job name registered in `definitions.py` and `ingest_factory.SERIAL_JOB_NAMES`.
RECONCILE_JOB_NAME = "bronze_registry_reconcile_job"

# Run-time cap enforced by Dagster run monitoring (OPS-35). Thirty minutes
# leaves ample headroom to register a backlog of missing Bronze tables after
# a ClickHouse restore without letting a dead worker hold the serial slot.
RUN_LIMIT_ENV = "DAGSTER_RUN_LIMIT_BRONZE_REGISTRY_RECONCILE_JOB_SECONDS"
DEFAULT_RUN_LIMIT_SECONDS = 1_800

# Sensor poll cadence: checks once a minute so startup or a newly orphaned
# table is detected promptly without hammering Lakekeeper or ClickHouse.
SENSOR_INTERVAL_SECONDS = 60

# Safety bound on Iceberg REST `listTables` pagination so a broken server
# repeating the same `next-page-token` cannot spin forever.
MAX_LIST_PAGES = 100

RECONCILE_AUTHOR = "bronze_reconcile"

# Fixed per-table skip reasons (never raw upstream error text).
SKIP_REASON_SECONDARY_SLUG = "slug held by secondary registry (bronze_meta_sec)"
SKIP_REASON_INVALID_IDENTIFIER = "table name is not a plain lower-case identifier"
SKIP_REASON_METADATA_UNREADABLE = "could not read table metadata from Lakekeeper"
SKIP_REASON_REGISTRATION_FAILED = "failed to register table in bronze_meta"


def _env(name: str, default: str) -> str:
    value = os.environ.get(name, "").strip()
    return value or default


def _env_int(name: str, default: int) -> int:
    raw = os.environ.get(name, "").strip()
    if not raw:
        return default
    try:
        parsed = int(raw)
    except ValueError:
        return default
    return parsed if parsed > 0 else default


def _read_token_file(path: str) -> str:
    """Read a mounted Lakekeeper bearer token file if present.

    A missing file is not an error on its own: stacks that authenticate via
    `CH_OAUTH_CLIENT_ID` do not mount a static token file.
    """
    if not path or not os.path.exists(path):
        return ""
    with open(path, encoding="utf-8") as handle:
        return handle.read().strip()


@dataclass(frozen=True)
class BronzeReconcileConfig:
    """Runtime settings for Bronze catalog reconciliation.

    No hardcoded secrets: credentials come exclusively from the environment
    (ClickHouse credentials via `ClickHouseTarget.from_env()`, Lakekeeper
    auth via `CH_OAUTH_CLIENT_ID`/`CH_OAUTH_SERVER_URI` or
    `LAKEKEEPER_TOKEN_FILE`).
    """

    ch: ClickHouseTarget
    lakekeeper_catalog_uri: str
    lakekeeper_warehouse: str
    ch_oauth_client_id: str
    ch_oauth_server_uri: str
    lakekeeper_token_file: str = ""
    lakekeeper_token: str = ""
    namespace: str = "bronze"
    http_timeout_seconds: int = 30
    check_secondary_registry: bool = True

    @classmethod
    def from_env(cls) -> "BronzeReconcileConfig":
        token_file = _env("LAKEKEEPER_TOKEN_FILE", "")
        check_secondary_raw = os.environ.get(
            "BRONZE_RECONCILE_CHECK_SECONDARY", "true"
        ).strip()
        return cls(
            ch=ClickHouseTarget.from_env(),
            lakekeeper_catalog_uri=_env(
                "LAKEKEEPER_CATALOG_URI", "http://lakekeeper:8181/catalog"
            ).rstrip("/"),
            lakekeeper_warehouse=_env("LAKEKEEPER_WAREHOUSE", "default"),
            ch_oauth_client_id=_env("CH_OAUTH_CLIENT_ID", ""),
            ch_oauth_server_uri=_env("CH_OAUTH_SERVER_URI", ""),
            lakekeeper_token_file=token_file,
            lakekeeper_token=_read_token_file(token_file),
            namespace=_env("BRONZE_RECONCILE_NAMESPACE", "bronze"),
            http_timeout_seconds=_env_int("BRONZE_RECONCILE_HTTP_TIMEOUT_SECONDS", 30),
            check_secondary_registry=check_secondary_raw != "false",
        )


@dataclass(frozen=True)
class RegistrySnapshot:
    """Tables and slugs already known to ClickHouse's primary and secondary
    Bronze catalog registries."""

    primary_tables: frozenset[str]
    primary_slugs: frozenset[str]
    secondary_tables: frozenset[str]
    secondary_slugs: frozenset[str]


def _slug_for_table(table: str) -> str:
    """Mirror `connector_catalog.register_loaded_table`'s slug derivation."""
    return table.replace("_", "-")


def _authenticate_lakekeeper(cfg: BronzeReconcileConfig) -> tuple[str, str]:
    """Obtain a Lakekeeper bearer token and resolve the warehouse REST prefix.

    Reuses `maintenance.mint_lakekeeper_read_token` and
    `maintenance.resolve_catalog_prefix` (AGENTS.md rule 4). Fails closed
    with `Failure(allow_retries=False)` when credentials are missing or the
    token/config endpoints reject the request.
    """
    token: str | None = None
    if cfg.ch_oauth_client_id:
        try:
            token = maintenance.mint_lakekeeper_read_token(cfg)  # type: ignore[arg-type]
        except requests.RequestException:
            raise Failure(
                "the Iceberg catalog's token endpoint refused the request — "
                "check CH_OAUTH_SERVER_URI and CH_OAUTH_CLIENT_ID",
                allow_retries=False,
            ) from None
        except RuntimeError:
            raise Failure(
                "the Iceberg catalog's token endpoint returned no access token — "
                "check CH_OAUTH_CLIENT_ID and CH_OAUTH_SERVER_URI",
                allow_retries=False,
            ) from None
    elif cfg.lakekeeper_token:
        token = cfg.lakekeeper_token

    if not token:
        raise Failure(
            "no Lakekeeper catalog credential is configured — set "
            "CH_OAUTH_CLIENT_ID + CH_OAUTH_SERVER_URI (or LAKEKEEPER_TOKEN_FILE) "
            "so Bronze catalog reconciliation can authenticate",
            allow_retries=False,
        )

    try:
        prefix = maintenance.resolve_catalog_prefix(cfg, token)  # type: ignore[arg-type]
    except requests.RequestException:
        raise Failure(
            "the Iceberg catalog's /v1/config endpoint failed — check "
            "LAKEKEEPER_CATALOG_URI, LAKEKEEPER_WAREHOUSE, and Lakekeeper credentials",
            allow_retries=False,
        ) from None
    except RuntimeError:
        raise Failure(
            "the Iceberg catalog returned no warehouse prefix — check "
            "LAKEKEEPER_WAREHOUSE and LAKEKEEPER_CATALOG_URI",
            allow_retries=False,
        ) from None

    return token, prefix


def list_lakekeeper_bronze_tables(
    cfg: BronzeReconcileConfig,
    *,
    token: str,
    prefix: str,
) -> list[str]:
    """List every table name in Lakekeeper's `bronze` namespace via the
    Iceberg REST catalog (`GET /v1/{prefix}/namespaces/{ns}/tables`).

    Supports Iceberg REST pagination (`next-page-token`) up to
    `MAX_LIST_PAGES`. Raises `Failure(allow_retries=False)` on HTTP, network,
    or malformed-response errors so a broken catalog never looks like an
    empty namespace.
    """
    base_url = (
        f"{cfg.lakekeeper_catalog_uri}/v1/{prefix}"
        f"/namespaces/{cfg.namespace}/tables"
    )
    headers = {"Authorization": f"Bearer {token}"}
    tables: list[str] = []
    seen_tokens: set[str] = set()
    page_token: str | None = None

    for _ in range(MAX_LIST_PAGES):
        params: dict[str, str] = {}
        if page_token:
            params["pageToken"] = page_token
        try:
            resp = requests.get(
                base_url,
                params=params,
                headers=headers,
                timeout=cfg.http_timeout_seconds,
            )
            resp.raise_for_status()
            body = resp.json()
        except (requests.RequestException, ValueError):
            raise Failure(
                f"could not list tables in Lakekeeper namespace {cfg.namespace!r} — "
                "check LAKEKEEPER_CATALOG_URI, LAKEKEEPER_WAREHOUSE, and catalog auth",
                allow_retries=False,
            ) from None

        if not isinstance(body, dict) or not isinstance(body.get("identifiers"), list):
            raise Failure(
                f"Lakekeeper returned a malformed table list for namespace {cfg.namespace!r}",
                allow_retries=False,
            )

        for ident in body["identifiers"]:
            if not isinstance(ident, dict):
                continue
            name = ident.get("name")
            if isinstance(name, str) and name.strip():
                tables.append(name.strip())

        next_token = body.get("next-page-token")
        if not next_token or not isinstance(next_token, str):
            break
        if next_token in seen_tokens:
            break
        seen_tokens.add(next_token)
        page_token = next_token

    return sorted(set(tables))


def _is_missing_table_error(exc: requests.HTTPError) -> bool:
    """Whether a ClickHouse HTTP error means the registry table or database
    does not exist yet (e.g. fresh stack or post-restore before first write).

    ClickHouse returns HTTP 404 with `UNKNOWN_TABLE` (code 60) or
    `UNKNOWN_DATABASE` (code 81) for a missing table/database. Auth errors
    (401/403) and server errors (5xx) return False so they fail closed.
    """
    resp = exc.response
    if resp is None or resp.status_code != 404:
        return False
    body = resp.text or ""
    return "UNKNOWN_TABLE" in body or "UNKNOWN_DATABASE" in body


def _query_registry_entries(
    ch: ClickHouseTarget,
    table_literal: str,
) -> tuple[frozenset[str], frozenset[str]]:
    """Read `(table_names, slugs)` from one `lake.<prefix>.dataset_catalog`
    table.

    `table_literal` is always one of the two fixed module-owned registry
    table names (`bronze_meta.dataset_catalog` or
    `bronze_meta_sec.dataset_catalog`) — never user input. Uses `FINAL` for
    the same reason `bronze_catalog._assert_slug_is_free` does: both tables
    are `ReplacingMergeTree ORDER BY slug`.
    """
    statement = (
        f"SELECT slug, table_name FROM lake.`{table_literal}` FINAL"
    )
    try:
        rows = ch.query_json(statement)
    except requests.HTTPError as exc:
        if _is_missing_table_error(exc):
            return frozenset(), frozenset()
        raise Failure(
            f"ClickHouse refused query against lake.`{table_literal}` — "
            "check CH_URL, CH_USER, and CH_PASSWORD",
            allow_retries=False,
        ) from None
    except (requests.RequestException, ValueError):
        raise Failure(
            f"could not query ClickHouse lake.`{table_literal}` — "
            "check CH_URL, CH_USER, and CH_PASSWORD",
            allow_retries=False,
        ) from None

    table_names: set[str] = set()
    slugs: set[str] = set()
    for row in rows:
        if not isinstance(row, dict):
            continue
        slug = row.get("slug")
        table_name = row.get("table_name")
        if isinstance(slug, str) and slug.strip():
            slugs.add(slug.strip())
        if isinstance(table_name, str) and table_name.strip():
            table_names.add(table_name.strip())
    return frozenset(table_names), frozenset(slugs)


def read_clickhouse_registry(cfg: BronzeReconcileConfig) -> RegistrySnapshot:
    """Read all currently registered Bronze table names and slugs from
    ClickHouse's primary (`bronze_meta`) and, when enabled, secondary
    (`bronze_meta_sec`) registries."""
    primary_tables, primary_slugs = _query_registry_entries(
        cfg.ch, "bronze_meta.dataset_catalog"
    )
    if cfg.check_secondary_registry:
        secondary_tables, secondary_slugs = _query_registry_entries(
            cfg.ch, "bronze_meta_sec.dataset_catalog"
        )
    else:
        secondary_tables, secondary_slugs = frozenset(), frozenset()
    return RegistrySnapshot(
        primary_tables=primary_tables,
        primary_slugs=primary_slugs,
        secondary_tables=secondary_tables,
        secondary_slugs=secondary_slugs,
    )


def _format_iceberg_type(raw_type: Any) -> str:
    """Render an Iceberg REST schema field type (primitive string or complex
    struct/list/map dict) as a readable column type string."""
    if isinstance(raw_type, str):
        return raw_type
    if isinstance(raw_type, dict):
        kind = raw_type.get("type")
        if kind == "list":
            return f"list<{_format_iceberg_type(raw_type.get('element'))}>"
        if kind == "map":
            key_t = _format_iceberg_type(raw_type.get("key"))
            val_t = _format_iceberg_type(raw_type.get("value"))
            return f"map<{key_t}, {val_t}>"
        if kind == "struct":
            return "struct"
        if isinstance(kind, str) and kind:
            return kind
    return "unknown"


def extract_iceberg_columns(document: dict[str, Any]) -> list[tuple[str, str, str]]:
    """Extract `(name, type, description)` tuples from a Lakekeeper Iceberg
    table metadata document, excluding dlt's `_dlt_*` bookkeeping columns."""
    metadata = document.get("metadata")
    if not isinstance(metadata, dict):
        return []

    schema: dict[str, Any] | None = None
    schemas = metadata.get("schemas")
    current_id = metadata.get("current-schema-id")
    if isinstance(schemas, list) and schemas:
        if current_id is not None:
            for candidate in schemas:
                if (
                    isinstance(candidate, dict)
                    and candidate.get("schema-id") == current_id
                ):
                    schema = candidate
                    break
        if schema is None and isinstance(schemas[-1], dict):
            schema = schemas[-1]
    elif isinstance(metadata.get("schema"), dict):
        schema = metadata["schema"]

    if not isinstance(schema, dict):
        return []

    fields = schema.get("fields")
    if not isinstance(fields, list):
        return []

    columns: list[tuple[str, str, str]] = []
    for field in fields:
        if not isinstance(field, dict):
            continue
        name = field.get("name")
        if not isinstance(name, str) or not name or name.startswith("_dlt_"):
            continue
        dtype = _format_iceberg_type(field.get("type"))
        doc = field.get("doc") if isinstance(field.get("doc"), str) else ""
        columns.append((name, dtype, doc))
    return columns


def fetch_table_columns(
    cfg: BronzeReconcileConfig,
    table: str,
    *,
    token: str,
    prefix: str,
) -> list[tuple[str, str, str]]:
    """Fetch one Bronze table's metadata from Lakekeeper and return its
    Iceberg schema columns (excluding `_dlt_*`)."""
    url = (
        f"{cfg.lakekeeper_catalog_uri}/v1/{prefix}"
        f"/namespaces/{cfg.namespace}/tables/{table}"
    )
    resp = requests.get(
        url,
        headers={"Authorization": f"Bearer {token}"},
        timeout=cfg.http_timeout_seconds,
    )
    resp.raise_for_status()
    document = resp.json()
    if not isinstance(document, dict):
        raise ValueError("Lakekeeper table metadata response is not a JSON object")
    return extract_iceberg_columns(document)


def find_missing_bronze_tables(
    cfg: BronzeReconcileConfig,
    *,
    token: str | None = None,
    prefix: str | None = None,
) -> tuple[list[str], RegistrySnapshot, str, str]:
    """Return `(catalog_tables, registry, token, prefix)` after authenticating
    against Lakekeeper and reading ClickHouse's primary/secondary registries."""
    if token is None or prefix is None:
        token, prefix = _authenticate_lakekeeper(cfg)
    catalog_tables = list_lakekeeper_bronze_tables(cfg, token=token, prefix=prefix)
    registry = read_clickhouse_registry(cfg)
    return catalog_tables, registry, token, prefix


def _classify_reconcile_candidates(
    catalog_tables: list[str],
    registry: RegistrySnapshot,
) -> tuple[list[str], list[str], list[dict[str, str]]]:
    """Partition Lakekeeper Bronze tables into:
    - `already_registered`: present in `bronze_meta.dataset_catalog` (never touched)
    - `missing`: eligible to be registered now
    - `skipped`: invalid identifiers or slugs held by `bronze_meta_sec` (DATA-40)
    """
    already_registered: list[str] = []
    missing: list[str] = []
    skipped: list[dict[str, str]] = []

    for table in catalog_tables:
        slug = _slug_for_table(table)
        if table in registry.primary_tables or slug in registry.primary_slugs:
            already_registered.append(table)
            continue
        if slug in registry.secondary_slugs or table in registry.secondary_tables:
            skipped.append({"table": table, "reason": SKIP_REASON_SECONDARY_SLUG})
            continue
        if not is_plain_table_name(table):
            skipped.append({"table": table, "reason": SKIP_REASON_INVALID_IDENTIFIER})
            continue
        missing.append(table)

    return already_registered, missing, skipped


def reconcile_bronze_registry(
    context: Any,
    cfg: BronzeReconcileConfig,
    *,
    register_fn: Callable[..., int] = register_loaded_table,
) -> dict[str, Any]:
    """Detect Bronze Iceberg tables present in Lakekeeper but missing from
    ClickHouse `lake.bronze_meta.dataset_catalog` and register them via
    `connector_catalog.register_loaded_table`.

    Already-registered tables are never overwritten. Secondary-owned slugs
    (`bronze_meta_sec`) and per-table registration failures are recorded in
    `skipped` so every other missing table still heals in the same run.
    """
    catalog_tables, registry, token, prefix = find_missing_bronze_tables(cfg)
    already_registered, missing, skipped = _classify_reconcile_candidates(
        catalog_tables, registry
    )

    registered: list[str] = []
    for table in missing:
        try:
            columns = fetch_table_columns(cfg, table, token=token, prefix=prefix)
        except (requests.RequestException, ValueError):
            context.log.warning(
                f"bronze_reconcile: skipping {table!r} — {SKIP_REASON_METADATA_UNREADABLE}"
            )
            skipped.append({"table": table, "reason": SKIP_REASON_METADATA_UNREADABLE})
            continue

        try:
            register_fn(
                table,
                description=(
                    f"Bronze Iceberg table reconciled from Lakekeeper namespace "
                    f"{cfg.namespace} (DATA-68)."
                ),
                author=RECONCILE_AUTHOR,
                columns=columns if columns else None,
                ch=cfg.ch,
            )
        except SchemaDriftError:
            # R10: schema drift in `bronze_meta` is a whole-registry invariant
            # violation, never a per-table skip.
            raise Failure(
                "R10 schema drift detected in lake.bronze_meta.* during "
                "Bronze catalog reconciliation — reconcile the registry schema",
                allow_retries=False,
            ) from None
        except SlugConflictError:
            context.log.warning(
                f"bronze_reconcile: skipping {table!r} — {SKIP_REASON_SECONDARY_SLUG}"
            )
            skipped.append({"table": table, "reason": SKIP_REASON_SECONDARY_SLUG})
            continue
        except Exception:  # noqa: BLE001 -- per-table degraded failure; remaining tables must still heal
            context.log.warning(
                f"bronze_reconcile: skipping {table!r} — {SKIP_REASON_REGISTRATION_FAILED}"
            )
            skipped.append({"table": table, "reason": SKIP_REASON_REGISTRATION_FAILED})
            continue

        registered.append(table)

    context.log.info(
        f"bronze_reconcile: catalog={len(catalog_tables)} "
        f"already_registered={len(already_registered)} "
        f"registered={len(registered)} skipped={len(skipped)}"
    )
    return {
        "catalog_tables": len(catalog_tables),
        "already_registered": already_registered,
        "registered": registered,
        "skipped": skipped,
    }


@op(
    retry_policy=DEFAULT_RETRY_POLICY,
    tags=source_metadata(
        "dispar_orchestrate/bronze_reconcile.py::reconcile_bronze_registry_op",
        reads=[
            "Lakekeeper Iceberg REST catalog (bronze namespace)",
            "ClickHouse lake.bronze_meta.dataset_catalog",
            "ClickHouse lake.bronze_meta_sec.dataset_catalog",
        ],
        writes=[
            "ClickHouse lake.bronze_meta.dataset_catalog",
            "ClickHouse lake.bronze_meta.dataset_sync",
            "ClickHouse lake.bronze_meta.dataset_column",
        ],
    ),
)
def reconcile_bronze_registry_op(context) -> dict[str, Any]:
    """Reconcile missing Bronze catalog registry rows from Lakekeeper."""
    return reconcile_bronze_registry(context, BronzeReconcileConfig.from_env())


# The `dagster/max_runtime` tag is what run monitoring enforces (OPS-35), and
# `lakehouse/serial` (OPS-37) keeps two reconcile runs from racing on the
# same `lake.bronze_meta.*` tables.
@job(
    name=RECONCILE_JOB_NAME,
    tags=job_tags(RECONCILE_JOB_NAME, RUN_LIMIT_ENV, DEFAULT_RUN_LIMIT_SECONDS),
)
def bronze_registry_reconcile_job() -> None:
    """`DAGSTER_LOCATION`-visible job name: `bronze_registry_reconcile_job`."""
    reconcile_bronze_registry_op()


# Every 30 minutes with `default_status=RUNNING`: a schedule that ships
# STOPPED never runs until someone flips it in the Dagster UI, defeating
# self-healing after a `NOT_REGISTERED` load or a ClickHouse backup restore.
# The schedule also serves as the bounded retry backstop if the sensor saw a
# missing table whose first reconcile attempt hit a transient error.
bronze_registry_reconcile_schedule = ScheduleDefinition(
    name="bronze_registry_reconcile_schedule",
    job=bronze_registry_reconcile_job,
    cron_schedule="*/30 * * * *",
    default_status=DefaultScheduleStatus.RUNNING,
    description=(
        "Periodically reconciles Bronze Iceberg tables in Lakekeeper that are "
        "missing from ClickHouse lake.bronze_meta.dataset_catalog (DATA-68)."
    ),
)


def _missing_tables_fingerprint(missing: list[str]) -> str:
    """Deterministic 16-hex-char fingerprint for a sorted list of missing
    Bronze table names, used for the sensor cursor and `run_key`."""
    payload = "\n".join(sorted(missing)).encode("utf-8")
    return hashlib.sha256(payload).hexdigest()[:16]


def evaluate_reconcile_sensor(
    context: Any,
    cfg: BronzeReconcileConfig,
) -> RunRequest | SkipReason:
    """Sensor body split out of the decorator so unit tests can drive it
    directly with a config and mocked HTTP/ClickHouse (same pattern as
    `iceberg_sync.evaluate_sync_due`).

    - When no Lakekeeper Bronze table is missing from `bronze_meta`, clears
      any prior cursor and returns a `SkipReason`.
    - When missing tables are found, hashes their sorted names into a stable
      fingerprint / `run_key`. If `context.cursor` already equals that
      fingerprint, skips cleanly so the sensor does not spam duplicate runs
      every minute while a reconcile is queued/running; otherwise updates
      the cursor and returns a `RunRequest`.
    """
    catalog_tables, registry, _token, _prefix = find_missing_bronze_tables(cfg)
    _already_registered, missing, _skipped = _classify_reconcile_candidates(
        catalog_tables, registry
    )

    if not missing:
        if context.cursor:
            context.update_cursor("")
        return SkipReason(
            "all Lakekeeper bronze tables are already registered in "
            "bronze_meta.dataset_catalog"
        )

    fingerprint = _missing_tables_fingerprint(missing)
    if context.cursor == fingerprint:
        return SkipReason(
            f"reconcile already requested for {len(missing)} missing bronze "
            f"table(s): {', '.join(missing)}"
        )

    context.update_cursor(fingerprint)
    return RunRequest(
        run_key=f"bronze-reconcile-{fingerprint}",
        tags={
            "lakehouse/reconcile-trigger": "sensor",
            "lakehouse/reconcile-missing-count": str(len(missing)),
        },
    )


# `default_status=RUNNING` so reconciliation fires promptly on stack startup
# (e.g. immediately after a ClickHouse restore) or when a `NOT_REGISTERED`
# upload leaves an orphaned Bronze table in Lakekeeper — a sensor that ships
# STOPPED never heals anything until someone notices and enables it in the UI.
@sensor(
    job=bronze_registry_reconcile_job,
    minimum_interval_seconds=SENSOR_INTERVAL_SECONDS,
    default_status=DefaultSensorStatus.RUNNING,
    description=(
        "Detects Lakekeeper bronze tables missing from ClickHouse "
        "lake.bronze_meta.dataset_catalog on startup and every minute, "
        "triggering bronze_registry_reconcile_job with a stable run_key (DATA-68)."
    ),
)
def bronze_registry_reconcile_sensor(context):
    """Trigger `bronze_registry_reconcile_job` when Lakekeeper holds Bronze
    tables missing from `lake.bronze_meta.dataset_catalog`."""
    return evaluate_reconcile_sensor(context, BronzeReconcileConfig.from_env())
