"""Builds one real Dagster job per console-authored pipeline (WS4 items
E1/E3, grand plan §6), plus a schedule when its authored schedule is a cron.

`createPipeline`/`generatePipelineFromPrompt` write a `pipeline_definition`
row. At code-load time this module reads `GET /api/pipelines/runnable`
(every `ready` or `paused` authored pipeline, with its definition, across
all tenants) and builds, per pipeline:

* an `authored__<id>` job that asks the API for the statement its stored
  definition compiles to, runs it, and writes its target (item E3, below);
* an `authored__<id>_schedule` when the pipeline's schedule is a five-field
  cron. `default_status` is RUNNING for a `ready` pipeline and STOPPED for a
  `paused` one: the schedule the author set is meant to fire, and one that
  is not wanted is paused from the console, which also switches this
  schedule off (`routes::pipelines::authored_status`);
* a single consolidated `authored_dependency_sensor` (`BLD-24` D4b,
  `LH-EXTRA-16`) that fetches the live `ready` trigger graph from
  `GET /api/pipelines/runnable/triggers` every 30 seconds and evaluates ALL
  dependency pipelines (`dependsOn` non-empty, `targetLag` unset) in one tick
  using a single `get_run_records(statuses=[SUCCESS], updated_after=cursor)`
  query, posting per-pipeline tick summaries to
  `POST /api/pipelines/runnable/trigger-checks`. Pausing or resuming a
  pipeline takes effect live on the next tick without per-pipeline `_after`
  sensors;
* a single consolidated `authored_chain_sensor` (`reupload_chain.py`,
  `BLD-24` D4b) for Bronze re-upload cascades;
* a single consolidated `authored_lag_sensor` (`BLD-24` D4a, `LH-BLD-1-12`)
  that calls `POST /api/pipelines/runnable/lag-checks` every 30 seconds for
  every active target-lag pipeline (`targetLag` set, `status == 'ready'`).
  Total authored sensors across the entire fleet is constant **3**, whether
  N is 0, 10, or 1,000.

   Two upstreams are per-table rather than per-job: `file_ingest_job` loads
   ONE uploaded file into ONE Bronze table per run, and `ingest_job` loads
   EVERY selected object of ONE connector into Bronze per run while being
   the SAME job for every connector. A pipeline that names either counts
   only the SUCCESS runs that loaded ITS source table (DATA-19 / D1, BLD-4
   / D1); a load of another table is a run of a different chain. See
   `_latest_record_for_table` and `_latest_record_for_ingest_table` for how
   each job's loaded table is read, and the plan
   `docs/superpowers/plans/2026-10-15-bld-4-ingest-upstream-filter.md`.

The API asks the webserver to reload this code location whenever a
pipeline becomes ready, is edited, paused, resumed or deleted
(`routes::authored_pipelines::reload_orchestrator`). The code location runs
`dagster code-server start`, which re-imports this module on reload.

# The gaps this used to document, and how they closed

Earlier this module read `GET /api/pipelines`, which (1) carried no
`definition` on authored rows and (2) is tenant-scoped, while the
`authored-pipeline-scheduler` service identity has no tenant, so it saw no
authored rows at all; and (3) `PIPELINE_RUN_TOKEN` was never passed to any
container. `GET /api/pipelines/runnable` answers (1) and (2): it returns
definitions, across tenants, to service identities only. `docker-compose.yml`
now passes `PIPELINE_RUN_TOKEN` to both `lakehouse-api` and this code
location, answering (3).

Authenticates the same way `agent_runs.py`/`gold_export.py` do: a bearer
token from `PIPELINE_RUN_TOKEN`.

# Reading a Bronze source

A Bronze table is Iceberg in Lakekeeper, not a ClickHouse database: this
stack's ClickHouse has `serving`, `silver` and `lake` only. The API names
that read when it compiles the pipeline (`pipeline_compile.rs`), and this
module attaches `allow_database_iceberg = 1` to every statement whose
compiled text reads it — the `readsIceberg` flag `_compiled_sql` gets back
from the API decides. `_reading` carries the detail.

# The Gold zone (BLD-19)

Gold marts are ClickHouse tables in `serving`: it is the only Gold database
`routes::catalog` lists (`WHERE database IN ('silver','serving')`, returned as
`serving.<name>` with `layer: gold`) and the one `routes::lineage` names
`table:serving.<name>`. A stored pipeline can still carry `gold` as its source
or target zone from before that rule; `_canonical_clickhouse_zone` maps it to
`serving` here so a run never `CREATE`s an orphan `gold` database that neither
the catalog nor lineage lists. `bronze` is deliberately not mapped: refusing
it as a target is the rule these runs fail with, not a spelling to fold away.

BLD-1 part 1 / D14: this module no longer builds SQL. It asks the API for
the statement (`POST /api/pipelines/runnable/{id}/compile`) and runs it.

The database that names it is the API's own `ICEBERG_QUERY_DB`
(`icecat_api` in compose), because the API's policy rewriter only recognises
a governed table under that name — a pipeline read through any other database
was never rewritten at all (BLD-1 / D5).

# Reading as the pipeline's author

BLD-1 part 1 / D4 and D14: the API compiles the pipeline's stored definition
and rewrites it as its recorded author (`pipeline_definition.run_as`), and
only the text it returns reaches ClickHouse. A pipeline with no recorded
author, or one whose author has been deactivated, is refused with a fixed
message (409) that no retry can fix; a refused definition or construct is
refused the same way (422). A transport failure still propagates, because
that IS retryable and used to be.
"""

from __future__ import annotations

import json
import os
import tempfile
import time
from dataclasses import dataclass
from datetime import datetime, timezone
from typing import Any, NoReturn, Sequence
from urllib.parse import quote

import requests
from dagster import (
    AssetKey,
    AssetMaterialization,
    DagsterRunStatus,
    DefaultScheduleStatus,
    DefaultSensorStatus,
    Failure,
    Field,
    RetryPolicy,
    RunRequest,
    RunsFilter,
    ScheduleDefinition,
    SkipReason,
    job,
    op,
    sensor,
)

from dispar_orchestrate import module_gate, op_metadata
from dispar_orchestrate.bronze_catalog import (
    ClickHouseTarget,
    _ch_exec,
    _ch_query_json,
    _sanitize_error_text,
)
from dispar_orchestrate.file_ingest import JOB_NAME as FILE_INGEST_JOB
from dispar_orchestrate.iceberg_sync import request_iceberg_sync
from dispar_orchestrate.incremental_write import (
    IncrementalConfig,
    PreparedWrite,
    abort_write,
    commit_write,
    prepare_write,
)
from dispar_orchestrate.ingest_factory import job_tags

# How long one run of an authored job may run, in seconds. An authored
# pipeline is a load, so it gets the same six hours `ingest_job` gets: the
# longest authored run measured on staging on 2026-11-16 was 59 s.
RUN_LIMIT_ENV = "DAGSTER_RUN_LIMIT_AUTHORED_JOB_SECONDS"
DEFAULT_RUN_LIMIT_SECONDS = 21_600


def _env(name: str, default: str) -> str:
    value = os.environ.get(name, "").strip()
    return value if value else default


# BLD-22 / LH-EXTRA-16: last-known-good catalog cache path and bounded fetch
# retry budget. A transient API error during Dagster code-location load must
# never silently wipe every authored job to `[]`.
CATALOG_CACHE_PATH_ENV = "AUTHORED_CATALOG_CACHE_PATH"
DEFAULT_CATALOG_CACHE_PATH = os.path.join(
    tempfile.gettempdir(), "dispar_authored_catalog.json"
)
_FETCH_MAX_ATTEMPTS = 3
_FETCH_BACKOFF_SECONDS: tuple[float, ...] = (0.5, 1.5)


@dataclass(frozen=True)
class AuthoredPipelineConfig:
    api_url: str
    run_token: str
    # BLD-22: path where the last-known-good runnable catalog is persisted
    # atomically after every successful fetch. Empty string disables disk
    # caching (used by unit tests that instantiate config directly without
    # a temp path).
    catalog_cache_path: str = ""
    # BLD-1 part 1 / D14: there is no catalog-database setting here any more.
    # The API owns `ICEBERG_QUERY_DB` — it compiles a Bronze input through it
    # and answers `readsIceberg`, which is all this module needs.

    @classmethod
    def from_env(cls) -> "AuthoredPipelineConfig":
        return cls(
            api_url=_env("LAKEHOUSE_API_URL", "http://lakehouse-api:8080"),
            run_token=_env("PIPELINE_RUN_TOKEN", ""),
            catalog_cache_path=_env(CATALOG_CACHE_PATH_ENV, DEFAULT_CATALOG_CACHE_PATH),
        )


def _headers(cfg: AuthoredPipelineConfig) -> dict[str, str]:
    """Same two-header shape `agent_runs._headers` sends: `Authorization:
    Bearer` clears `auth_gate`'s floor, `x-run-token` is a
    belt-and-suspenders duplicate some routes check directly."""
    if not cfg.run_token:
        return {}
    return {"Authorization": f"Bearer {cfg.run_token}", "x-run-token": cfg.run_token}


RUNNABLE_STATUSES = ("ready", "paused")


def _filter_runnable_pipelines(pipelines: list[Any]) -> list[dict[str, Any]]:
    """Keep only well-formed runnable pipeline rows; skip malformed rows with a
    warning so one corrupt entry in the payload never crashes code-location
    load (`BLD-22`)."""
    valid: list[dict[str, Any]] = []
    for index, p in enumerate(pipelines):
        if not isinstance(p, dict):
            print(
                f"WARNING: dispar_orchestrate.authored_factory: skipping non-object "
                f"pipeline entry at index {index}"
            )
            continue
        status = p.get("status")
        definition = p.get("definition")
        if status not in RUNNABLE_STATUSES or not definition:
            continue
        pipeline_id = p.get("id")
        if not isinstance(pipeline_id, str) or not pipeline_id.strip() or not isinstance(definition, dict):
            print(
                f"WARNING: dispar_orchestrate.authored_factory: skipping malformed "
                f"runnable pipeline entry at index {index} (id={pipeline_id!r})"
            )
            continue
        valid.append(p)
    return valid


def _write_catalog_cache(cache_path: str, pipelines: list[dict[str, Any]]) -> None:
    """Atomically write the last-known-good runnable catalog (`BLD-22`) via a
    temp file in the same directory + `os.replace`, so a crash mid-write can
    never leave a half-written cache file."""
    if not cache_path:
        return
    tmp_path: str | None = None
    try:
        parent = os.path.dirname(os.path.abspath(cache_path))
        os.makedirs(parent, exist_ok=True)
        fd, tmp_path = tempfile.mkstemp(prefix=".authored_catalog_", suffix=".tmp", dir=parent)
        try:
            with os.fdopen(fd, "w", encoding="utf-8") as fh:
                json.dump({"pipelines": pipelines}, fh)
                fh.flush()
                os.fsync(fh.fileno())
        except BaseException:
            if tmp_path and os.path.exists(tmp_path):
                try:
                    os.unlink(tmp_path)
                except OSError:
                    pass
            raise
        os.replace(tmp_path, cache_path)
    except OSError as exc:
        print(
            f"WARNING: dispar_orchestrate.authored_factory: could not persist "
            f"authored catalog cache to {cache_path!r} ({exc})"
        )


def _read_catalog_cache(cache_path: str) -> list[dict[str, Any]] | None:
    """Read and validate the last-known-good catalog cache, or `None` when
    missing or unreadable (`BLD-22`)."""
    if not cache_path or not os.path.exists(cache_path):
        return None
    try:
        with open(cache_path, "r", encoding="utf-8") as fh:
            body = json.load(fh)
    except (OSError, ValueError) as exc:
        print(
            f"WARNING: dispar_orchestrate.authored_factory: cached catalog at "
            f"{cache_path!r} is unreadable ({exc})"
        )
        return None
    if not isinstance(body, dict) or not isinstance(body.get("pipelines"), list):
        print(
            f"WARNING: dispar_orchestrate.authored_factory: cached catalog at "
            f"{cache_path!r} has invalid shape"
        )
        return None
    return _filter_runnable_pipelines(body["pipelines"])


def _fetch_authored_pipelines(cfg: AuthoredPipelineConfig) -> list[dict[str, Any]]:
    """Fetch every runnable (`ready` or `paused`) authored pipeline that
    carries a `definition` payload, with bounded retries and a last-known-good
    disk cache (`BLD-22` / `LH-EXTRA-16`) -- never raises (mirrors
    `agent_runs._fetch_schedulable_employees`; this module imports at Dagster
    code-load time, alongside every other job/schedule in this code location,
    so an uncaught exception here would take all of them down).

    On a transient fetch failure, retries up to `_FETCH_MAX_ATTEMPTS` times
    with bounded exponential backoff. On final failure:
    - If a valid last-known-good cache exists at `cfg.catalog_cache_path`,
      loads it and logs `CATALOG=cached count=<N>` instead of wiping all
      authored jobs to `[]`.
    - Otherwise logs `CATALOG=unavailable` and returns `[]`.

    When `PIPELINE_RUN_TOKEN` is unset, authored scheduling is deliberately
    inert (no HTTP call, no cache read).
    """
    if not cfg.run_token:
        print(
            "dispar_orchestrate.authored_factory: PIPELINE_RUN_TOKEN is unset; "
            "loading with zero authored-pipeline jobs"
        )
        return []

    last_failure_reason = ""
    for attempt in range(1, _FETCH_MAX_ATTEMPTS + 1):
        try:
            resp = requests.get(
                f"{cfg.api_url}/api/pipelines/runnable",
                headers=_headers(cfg),
                timeout=10,
            )
            # `ADM-5` D15: pipelines is switched off. Build no authored jobs
            # (including no stale cache) and log it once, not once per retry.
            if module_gate.response_is_module_disabled(resp):
                module_gate.log_module_disabled_once(
                    "pipelines", "/api/pipelines/runnable"
                )
                return []
            resp.raise_for_status()
            body = resp.json()
        except requests.RequestException as exc:
            last_failure_reason = f"request_error: {exc}"
        except ValueError as exc:
            last_failure_reason = f"non_json_body: {exc}"
        else:
            if not isinstance(body, dict) or not isinstance(body.get("pipelines"), list):
                got = type(body.get("pipelines")).__name__ if isinstance(body, dict) else type(body).__name__
                last_failure_reason = f"invalid_shape: expected list for 'pipelines', got {got}"
            else:
                skipped = body.get("skipped")
                if isinstance(skipped, list) and skipped:
                    print(
                        f"WARNING: dispar_orchestrate.authored_factory: /api/pipelines/runnable "
                        f"skipped {len(skipped)} corrupt pipeline row(s): {skipped!r}"
                    )
                valid = _filter_runnable_pipelines(body["pipelines"])
                _write_catalog_cache(cfg.catalog_cache_path, valid)
                return valid

        if attempt < _FETCH_MAX_ATTEMPTS:
            delay = _FETCH_BACKOFF_SECONDS[min(attempt - 1, len(_FETCH_BACKOFF_SECONDS) - 1)]
            print(
                f"WARNING: dispar_orchestrate.authored_factory: attempt {attempt}/{_FETCH_MAX_ATTEMPTS} "
                f"fetching {cfg.api_url!r} failed ({last_failure_reason}); retrying in {delay}s"
            )
            time.sleep(delay)

    cached = _read_catalog_cache(cfg.catalog_cache_path)
    if cached is not None:
        print(
            f"WARNING: dispar_orchestrate.authored_factory: CATALOG=cached count={len(cached)} "
            f"path={cfg.catalog_cache_path!r} (live fetch from {cfg.api_url!r} failed after "
            f"{_FETCH_MAX_ATTEMPTS} attempts: {last_failure_reason})"
        )
        return cached

    print(
        f"WARNING: dispar_orchestrate.authored_factory: CATALOG=unavailable "
        f"(live fetch from {cfg.api_url!r} failed after {_FETCH_MAX_ATTEMPTS} attempts: "
        f"{last_failure_reason}; no valid cache at {cfg.catalog_cache_path!r})"
    )
    return []


# ── item E3: build_authored_job -- read, transform, write, FBIC stub ─────

# `POST /api/ai/enrich` (or any AI-enrichment endpoint) does not exist in
# this codebase -- verified by reading `rust/crates/lakehouse-api/src/
# routes/mod.rs`'s full `/api/ai/*` route list (`chat`, `tool`, `sessions`,
# `build-status`; no `enrich`) and `policy.rs`'s `POLICY_TABLE` (same four,
# no fifth). The grand plan's own text ("WS7 defines POST /api/ai/enrich")
# is NOT corroborated by WS7's actual plan document
# (`docs/superpowers/plans/2026-09-11-ws7-enforcement-citations-budgets.md`,
# grepped for "enrich"/"ai/enrich": no matches) -- so this reason names
# only the verified fact (no such route exists anywhere in this build),
# not the plan's unverified claim about which future workstream adds one.
FBIC_UNSUPPORTED_REASON = (
    "fbic: not available -- no AI-enrichment route (e.g. POST /api/ai/enrich) "
    "exists in this codebase; verified against rust/crates/lakehouse-api/src/"
    "routes/mod.rs's full /api/ai/* route list (chat, tool, sessions, "
    "build-status only) and policy.rs's POLICY_TABLE"
)

BRONZE_TARGET_REFUSED_REASON = (
    "a pipeline cannot write to bronze; bronze is written by ingestion"
)


def _canonical_clickhouse_zone(zone: str) -> str:
    """The one ClickHouse database a zone names (BLD-19): Gold is `serving`,
    the database `routes::catalog` lists and `routes::lineage` names. A stored
    definition can still say `gold` from before that rule; treating the two
    spellings as the same zone keeps such a pipeline writing to a database
    the catalog and lineage both list instead of creating an orphan `gold`
    one. `bronze` is left alone on purpose — its refusal as a target is a
    separate rule, not a spelling to normalise away.
    """
    return "serving" if zone == "gold" else zone


# BLD-7 / decision 3 + `DEC-15`: a pipeline's `connectorId` says where its
# data came from, never that the run should read the source again. The API
# refuses a connector on anything but one of that connector's Bronze tables
# on create/update, so a row that still names another zone predates that
# rule (or reached the table another way). Such a row is refused here with
# a fixed message that says what to edit: reading the zone it stores would
# be the second, direct read path `DEC-15` rules out, and running it
# silently would hide the mismatch.
CONNECTOR_SOURCE_NOT_BRONZE_REASON = (
    "this pipeline names a connector but its source zone is not bronze: a "
    "pipeline made from a connector reads one of that connector's Bronze "
    "tables. Edit the pipeline: choose bronze and one of the connector's "
    "tables, or clear its connector."
)


class AuthoredJobError(RuntimeError):
    """Raised inside an authored pipeline's op body for a condition this
    build genuinely cannot execute (see the two reasons above). Never
    caught -- the whole point is that the Dagster run fails loudly rather
    than reporting a fabricated or silently-partial result."""


def _dagster_safe_name(raw: str) -> str:
    """Dagster job/op names must match `^[A-Za-z0-9_]+$`
    (`dagster._core.definitions.utils.check_valid_chars`, same fact
    `agent_runs._schedule_name`'s doc comment cites) -- `pipeline_definition`
    ids are `pl-<slug>-<base36 millis>` (hyphenated), so hyphens (and any
    other non-matching character) are replaced with `_`."""
    return "".join(char if char.isalnum() or char == "_" else "_" for char in raw)


def _is_safe_ch_identifier(name: str) -> bool:
    """Defense in depth for a name pulled out of a stored
    `pipeline_definition` row before it is interpolated into a ClickHouse
    statement — the three fields this module still formats itself (`the
    source zone`, which the connector rule reads, and `target_zone`/
    `target_table`). They are validated server-side at `POST /api/pipelines`
    time, but this op re-checks rather than assuming that validation can
    never be bypassed by a future/older API version. The source table is not
    here: it is a `SELECT` the API compiled (BLD-1 part 1 / D14)."""
    return bool(name) and not name[0].isdigit() and all(c.isascii() and (c.isalnum() or c == "_") for c in name)


# ── Reading a Bronze source: BLD-3 / D1, D2 + BLD-1 part 1 / D14 ─────

# Bronze is not a ClickHouse database on this stack: `scripts/seed-clickhouse.sql`
# creates `serving`, `silver` and `lake` only. A Bronze table is Iceberg in
# Lakekeeper and is readable from ClickHouse ONLY through a
# `DataLakeCatalog` database, where the table's name is the catalog's own
# flat `bronze.<table>` (ADR 0004) -- `` <catalog db>.`bronze.<table>` ``.
# The API names that read (it owns `ICEBERG_QUERY_DB` and the rewriter that
# must recognise the table), and tells this module with `readsIceberg`
# whether the compiled statement reads it.

# Every statement that READS the catalog database needs this setting;
# ClickHouse refuses an Iceberg read without it. `maintenance.py` sends it
# on `SHOW TABLES` (`SETTINGS allow_database_iceberg=1`) and on its own
# `CREATE DATABASE ... DataLakeCatalog`, which is the precedent this
# module follows. It is attached per statement rather than as a session
# setting because `_ch_exec` is a stateless `requests.post` per statement:
# there is no session to set it on.
ICEBERG_READ_SETTINGS = "allow_database_iceberg = 1"


def _reading(reads_iceberg: bool, statement: str) -> str:
    """`statement`, plus `SETTINGS allow_database_iceberg = 1` when it
    reads the catalog database (D2). ClickHouse reads `SETTINGS` as the
    last clause of the `SELECT` it belongs to, so this is appended to the
    WHOLE statement -- after its `LIMIT 0`, after its `FORMAT`, never in
    the middle of a `FROM`."""
    if not reads_iceberg:
        return statement
    return f"{statement} SETTINGS {ICEBERG_READ_SETTINGS}"


# The API's answer to "I will not compile or run this for you, and asking
# again will not change my mind":
#   409 the pipeline has no author to read as (BLD-1 / D2), that author is
#       gone, or it belongs to no tenant;
#   404 a table the author's roles do not include (`GOV-7`; the run route
#       answers the same 404 Query Studio does, and review R1-S2 made it a
#       refusal here — it used to be retried);
#   422 the stored definition does not compile, or the rewrite refused it.
# Each carries a FIXED message written in this repository
# (`policy_engine::enforcement_error_message`, D2's own string, the
# definition's `steps[i]: ...`), which is why `_compiled_sql` can put it in
# an op failure without leaking anything: there is no upstream text in it.
_ENFORCE_REFUSAL_STATUSES = (404, 409, 422)

# Fallback when the API refuses but its body carries no `error` string. A
# fixed message of our own, never the raw body: an unexpected body is
# exactly the case where its text is least trustworthy.
_ENFORCE_REFUSAL_FALLBACK = (
    "the lakehouse API refused to compile this pipeline's query; "
    "see the API logs for the reason"
)

# Fixed text for a 2xx whose body is not the `{ "sql": ..., "readsIceberg":
# ... }` shape the route documents. Retrying the identical request cannot repair a response
# shape, so this is a refusal rather than a transient failure -- but it is
# OURS, not the API's, and it says nothing about what came back.
_ENFORCE_BAD_BODY = (
    "the lakehouse API returned an unreadable compile response for "
    "this pipeline's query"
)


class AuthoredEnforceRefused(RuntimeError):
    """The API refused a pipeline's `SELECT` in a way no retry can fix.

    A `RuntimeError` subclass, like [`AuthoredJobError`], so `_op_for_pipeline`
    wraps it in `Failure(allow_retries=False)` instead of spending the retry
    policy on a decision that will be identical on every attempt.
    """


def _refusal_message(resp: requests.Response) -> str:
    """The API's own fixed refusal text, or a fixed fallback of ours.

    Never echoes an arbitrary body: `error` is used only when it is a
    non-empty string, and everything else falls back. The body of a
    refusal is classified text by construction (every `ApiError` variant
    carries a message the API chose), which is what makes it safe to put
    in an op failure description at all.
    """
    try:
        body = resp.json()
    except ValueError:
        return _ENFORCE_REFUSAL_FALLBACK
    if isinstance(body, dict):
        message = body.get("error")
        if isinstance(message, str) and message.strip():
            return message
    return _ENFORCE_REFUSAL_FALLBACK


@dataclass(frozen=True)
class PublishedSql:
    """One step the API compiled as a table of its own (BLD-17 D4/P5)."""

    step: str
    zone: str
    table: str
    sql: str
    reads_iceberg: bool


@dataclass(frozen=True)
class CompiledRun:
    """What a run must write (BLD-17 S1-T9): the output, then every published
    step, and the choice a column change follows.

    `published` is empty for an API that predates the field, so an older API
    keeps working exactly as before (P15's compatibility is the save path's;
    this is the run path's).
    """

    sql: str
    reads_iceberg: bool
    published: tuple[PublishedSql, ...] = ()
    on_column_change: str = "replace"
    # BLD-22 / LH-EXTRA-16: live target (zone + table) from `compile_pipeline`
    # so a job loaded from a cached catalog never writes new SQL into a stale
    # table. `None` when talking to an older API that omits `target`.
    target_zone: str | None = None
    target_table: str | None = None
    # BLD-22 review fix (SHOULD-FIX S1): live materialization settings from
    # `compile_pipeline`, so a job loaded from a cached catalog never applies
    # stale incremental/partition rules to newly compiled SQL. Optional for
    # backward compatibility with an older API that omits them;
    # `incremental_column_present` distinguishes an explicit JSON `null` from
    # an omitted key.
    kind: str | None = None
    incremental_column: str | None = None
    incremental_column_present: bool = False
    incremental_strategy: str | None = None
    partition_granularity: str | None = None
    lookback_hours: int | None = None


def _published_sqls(
    body: Any, canonical_zone: Any, is_safe: Any
) -> tuple[PublishedSql, ...]:
    """Validate the compile answer's `published` list (BLD-17 D4).

    A value that is not a list of `{step, zone, table, sql, readsIceberg}`, or
    a zone/table that fails the factory's own identifier check or names
    Bronze, is [`AuthoredEnforceRefused`]: the writer would otherwise format an
    unsafe name into DDL, and a retry cannot change the answer. Zones go
    through the API's canonical spelling, so a legacy `gold` entry writes
    `serving` (BLD-19).
    """
    if body is None:
        return ()
    if not isinstance(body, list):
        raise AuthoredEnforceRefused(_ENFORCE_BAD_BODY)
    out: list[PublishedSql] = []
    for entry in body:
        if not isinstance(entry, dict):
            raise AuthoredEnforceRefused(_ENFORCE_BAD_BODY)
        step = entry.get("step")
        zone = entry.get("zone")
        table = entry.get("table")
        sql = entry.get("sql")
        reads_iceberg = entry.get("readsIceberg")
        if (
            not isinstance(step, str)
            or not step
            or not isinstance(zone, str)
            or not isinstance(table, str)
            or not isinstance(sql, str)
            or not isinstance(reads_iceberg, bool)
        ):
            raise AuthoredEnforceRefused(_ENFORCE_BAD_BODY)
        zone = canonical_zone(zone)
        if zone == "bronze":
            raise AuthoredEnforceRefused(_ENFORCE_BAD_BODY)
        if not is_safe(zone) or not is_safe(table):
            raise AuthoredEnforceRefused(_ENFORCE_BAD_BODY)
        out.append(
            PublishedSql(
                step=step,
                zone=zone,
                table=table,
                sql=sql,
                reads_iceberg=reads_iceberg,
            )
        )
    return tuple(out)


def _compiled_sql(cfg: AuthoredPipelineConfig, pipeline_id: str) -> CompiledRun:
    """What to RUN for this pipeline, and whether it reads Bronze: the API's
    compile of the stored definition, rewritten as the pipeline's recorded
    author, or [`AuthoredEnforceRefused`].

    This is BLD-1 part 1 / D4, D8 and D14's whole point. The API owns the
    definition compiler and the policy rewrite (the same masking and
    row-filter rewrite Query Studio, dashboards, alerts and the Gold export
    apply), and the returned text -- never anything this module composes --
    is what `_write_clickhouse_table` writes into the `CREATE TABLE ... AS`,
    the staging `INSERT` and every other statement that reads the source, so a
    pipeline cannot be used to copy a masked column into a Silver table in
    clear (`GOV-4`). `readsIceberg` says whether that text reads the catalog
    database, which decides `allow_database_iceberg` (`_reading`).

    # Errors

    [`AuthoredEnforceRefused`] when the API refuses (409/422) or answers with
    a body that is not `{ "sql": ..., "readsIceberg": ... }` -- neither of
    which a retry changes, so the op fails without retrying.

    [`module_gate.ModuleDisabledError`] when the API answers the
    `ADM-5` switched-off `404 module_disabled` body; the op treats it as a
    clean skip, not a retryable failure (`ADM-5 Opus review fix (B2)`).

    `requests.RequestException` propagates UNWRAPPED, and the op retries: an
    unreachable API, a timeout or a 5xx are the infrastructure failures the
    retry policy exists for.
    """
    path = f"/api/pipelines/runnable/{quote(pipeline_id, safe='')}/compile"
    resp = requests.post(
        f"{cfg.api_url}{path}",
        headers=_headers(cfg),
        timeout=60,
    )
    # `ADM-5` D15 + `ADM-5 Opus review fix (B2)`: check the switched-off answer
    # before the refusal statuses/raise_for_status. A 404 from a switched-off
    # pipelines module must skip cleanly, not be raised/retried as a failure
    # or reported as a vanished pipeline.
    if module_gate.response_is_module_disabled(resp):
        raise module_gate.ModuleDisabledError("pipelines", path)
    if resp.status_code in _ENFORCE_REFUSAL_STATUSES:
        raise AuthoredEnforceRefused(_refusal_message(resp))
    # Any other non-2xx (401 a token that is not the run identity, 404 a
    # pipeline that vanished without a reload, 5xx) raises here and is
    # retried, as before this call existed.
    resp.raise_for_status()
    try:
        body = resp.json()
    except ValueError as exc:
        raise AuthoredEnforceRefused(_ENFORCE_BAD_BODY) from exc
    if (
        not isinstance(body, dict)
        or not isinstance(body.get("sql"), str)
        or not isinstance(body.get("readsIceberg"), bool)
    ):
        raise AuthoredEnforceRefused(_ENFORCE_BAD_BODY)
    # BLD-17 D4: the published statements and the column choice travel with
    # the same answer, so one call tells this op everything it writes.
    published = _published_sqls(
        body.get("published"), _canonical_clickhouse_zone, _is_safe_ch_identifier
    )
    on_column_change = body.get("onColumnChange")
    if not isinstance(on_column_change, str):
        on_column_change = "replace"
    # BLD-22 / LH-EXTRA-16: validate live `target` when present so the op
    # uses the authoritative target from the API rather than a stale cached one.
    target_zone: str | None = None
    target_table: str | None = None
    raw_target = body.get("target")
    if raw_target is not None:
        if not isinstance(raw_target, dict):
            raise AuthoredEnforceRefused(_ENFORCE_BAD_BODY)
        t_zone = raw_target.get("zone")
        t_table = raw_target.get("table")
        if not isinstance(t_zone, str) or not isinstance(t_table, str):
            raise AuthoredEnforceRefused(_ENFORCE_BAD_BODY)
        if t_zone == "bronze" or not _is_safe_ch_identifier(t_zone) or not _is_safe_ch_identifier(t_table):
            raise AuthoredEnforceRefused(_ENFORCE_BAD_BODY)
        target_zone = t_zone
        target_table = t_table
    # BLD-22 review fix (SHOULD-FIX S1): parse and validate live incremental
    # settings returned by `compile_pipeline` so stale cached catalog rules
    # never apply old merge/partition settings to newly compiled SQL.
    kind: str | None = None
    if "kind" in body and body["kind"] is not None:
        raw_kind = body["kind"]
        if not isinstance(raw_kind, str) or not raw_kind.strip():
            raise AuthoredEnforceRefused(_ENFORCE_BAD_BODY)
        kind = raw_kind
    incremental_column: str | None = None
    incremental_column_present = "incrementalColumn" in body
    if incremental_column_present:
        raw_col = body["incrementalColumn"]
        if raw_col is not None and not isinstance(raw_col, str):
            raise AuthoredEnforceRefused(_ENFORCE_BAD_BODY)
        incremental_column = raw_col
    incremental_strategy: str | None = None
    if "incrementalStrategy" in body and body["incrementalStrategy"] is not None:
        raw_strategy = body["incrementalStrategy"]
        if not isinstance(raw_strategy, str) or not raw_strategy.strip():
            raise AuthoredEnforceRefused(_ENFORCE_BAD_BODY)
        incremental_strategy = raw_strategy
    partition_granularity: str | None = None
    if "partitionGranularity" in body and body["partitionGranularity"] is not None:
        raw_granularity = body["partitionGranularity"]
        if not isinstance(raw_granularity, str) or not raw_granularity.strip():
            raise AuthoredEnforceRefused(_ENFORCE_BAD_BODY)
        partition_granularity = raw_granularity
    lookback_hours: int | None = None
    if "lookbackHours" in body and body["lookbackHours"] is not None:
        raw_lookback = body["lookbackHours"]
        if isinstance(raw_lookback, bool) or not isinstance(raw_lookback, int):
            raise AuthoredEnforceRefused(_ENFORCE_BAD_BODY)
        lookback_hours = raw_lookback
    return CompiledRun(
        sql=body["sql"],
        reads_iceberg=body["readsIceberg"],
        published=published,
        on_column_change=on_column_change,
        target_zone=target_zone,
        target_table=target_table,
        kind=kind,
        incremental_column=incremental_column,
        incremental_column_present=incremental_column_present,
        incremental_strategy=incremental_strategy,
        partition_granularity=partition_granularity,
        lookback_hours=lookback_hours,
    )


def _publish_check(
    cfg: AuthoredPipelineConfig,
    pipeline_id: str,
    run_id: str,
    prepared: list[PreparedWrite],
) -> str | None:
    """Ask the API whether this run may publish, and answer its reason.

    Sends the tables the run STAGED with the strategy each one ended with and
    its staged row count (BLD-17 D5), so the API can compare the columns with
    the live table (P9) and run the blocking rules against the new rows (P11;
    P16 skips an empty incremental batch). `None` means "publish"; a string is
    D6's fixed sentence and the run must not commit.

    # Errors

    [`AuthoredEnforceRefused`] for 404/409/422 — the pipeline vanished, has no
    author, or the staged set is not the one it writes: no retry changes that.
    [`module_gate.ModuleDisabledError`] for the `ADM-5` switched-off
    `404 module_disabled` body (`ADM-5 Opus review fix (B2)`), which the op
    treats as a clean skip after dropping its staging tables.
    Any other non-2xx raises through `raise_for_status()` and stays retryable
    (an outage, a 503). A 2xx whose body is not `{publish: bool, reason?: str}`
    is [`AuthoredEnforceRefused`] too.
    """
    body = {
        "runId": run_id,
        "staged": [
            {
                "zone": prepared_write.zone,
                "table": prepared_write.table,
                "mode": prepared_write.mode,
                "rows": prepared_write.rows,
            }
            for prepared_write in prepared
        ],
    }
    path = f"/api/pipelines/runnable/{quote(pipeline_id, safe='')}/publish-check"
    resp = requests.post(
        f"{cfg.api_url}{path}",
        headers=_headers(cfg),
        json=body,
        timeout=60,
    )
    # `ADM-5` D15 + `ADM-5 Opus review fix (B2)`: the publish-check endpoint
    # lives under `/api/pipelines`; a switched-off pipelines module answers
    # this 404 body. Check it before the refusal statuses (which include 404)
    # and raise_for_status so the op aborts staging and skips cleanly.
    if module_gate.response_is_module_disabled(resp):
        raise module_gate.ModuleDisabledError("pipelines", path)
    if resp.status_code in _ENFORCE_REFUSAL_STATUSES:
        raise AuthoredEnforceRefused(_refusal_message(resp))
    # Any other non-2xx (401, 5xx) raises here and is retried: the API may be
    # restarting, and after the retries the run fails with nothing published.
    resp.raise_for_status()
    try:
        answer = resp.json()
    except ValueError as exc:
        raise AuthoredEnforceRefused(_ENFORCE_BAD_BODY) from exc
    if not isinstance(answer, dict) or not isinstance(answer.get("publish"), bool):
        raise AuthoredEnforceRefused(_ENFORCE_BAD_BODY)
    if answer["publish"]:
        return None
    reason = answer.get("reason")
    if not isinstance(reason, str) or not reason.strip():
        raise AuthoredEnforceRefused(_ENFORCE_BAD_BODY)
    return reason


def _ensure_target_table(
    target: ClickHouseTarget,
    target_zone: str,
    target_table: str,
    select_sql: str,
    reads_iceberg: bool,
) -> None:
    """Schema-on-write for an authored pipeline's target: create the
    database and (if it does not already exist) the table, inferring
    columns from `select_sql` via ClickHouse's own `CREATE TABLE ... AS
    SELECT ...` (`LIMIT 0` so this never inserts rows itself -- inserting
    is `_write_clickhouse_table`'s job, run every time this job runs, not
    only on first creation).

    `SELECT ... AS ... LIMIT 0` is the FIRST statement that may read a Bronze
    source, so it carries the read setting when it does (`_reading`); the
    `CREATE DATABASE` above it writes only and never carries one.

    BLD-19: the zone is normalised here as well as at the op boundary, so a
    legacy `gold` definition can never make this helper issue
    `CREATE DATABASE IF NOT EXISTS gold` — only `serving`, `silver`, `lake`,
    ... the catalog knows about."""
    target_zone = _canonical_clickhouse_zone(target_zone)
    _ch_exec(target, f"CREATE DATABASE IF NOT EXISTS {target_zone}")
    _ch_exec(
        target,
        _reading(
            reads_iceberg,
            f"CREATE TABLE IF NOT EXISTS {target_zone}.`{target_table}` "
            f"ENGINE = MergeTree ORDER BY tuple() AS {select_sql} LIMIT 0",
        ),
    )


def _write_clickhouse_table(
    target: ClickHouseTarget,
    target_zone: str,
    target_table: str,
    select_sql: str,
    reads_iceberg: bool,
) -> int:
    """REPLACE `target_zone.target_table` with `select_sql`'s rows,
    atomically, and return the actual number of rows written into the
    swapped-in target (`BLD-26` / `LH-BLD-15-03` / `LH-BLD-15-05`, rather than
    a net delta `after - before` that reported 0 on same-size rebuilds).

    Semantics: the function is a `REPLACE`, not an `APPEND`. The op that
    calls it (`_op_for_pipeline`) treats each run as a full snapshot of
    the pipeline's output -- a downstream that reads `serving.<table>`
    while this op is in the middle of writing would otherwise see a
    half-populated table (`AGENTS.md` "fail closed"; F1.4 plan #57).
    Inserting into the live target is the same bug a `TRUNCATE; INSERT`
    pair would have, just hidden by the INSERT's default appending
    semantics.

    Implementation: a staging table named
    `{target_zone}.__staging_{target_table}` holds the new rows. We
    `DROP TABLE IF EXISTS` any leftover from a prior failed attempt
    (idempotency under retry), `CREATE TABLE ... AS {select_sql}`
    (re-uses the `_ensure_target_table` shape so column inference is
    consistent), `INSERT INTO staging SELECT`, then
    `EXCHANGE TABLES ...` so the staging table's contents replace the
    live target in a single ClickHouse mutation step. The final
    `SELECT count()` reads the SWAPPED-IN target (its name is still
    `target_zone.target_table`; the staging table's contents moved
    there). The staging table is dropped in the same sequence so the
    next run's `DROP IF EXISTS` is a no-op.

    Failure modes (per AGENTS.md "no invented metrics"): any raise
    from `_ch_exec` propagates unwrapped -- a partial INSERT into the
    staging table leaves the live target unchanged, the staging table
    is dropped by the next run's `DROP IF EXISTS`, and the failing
    run is retryable because no committed write happened to the live
    target.
    """
    # BLD-19: normalise before ANY statement is formatted, so every table in
    # the swap sequence names the Gold database the catalog lists, whether
    # the stored definition says `serving` or a legacy `gold`.
    target_zone = _canonical_clickhouse_zone(target_zone)
    _ensure_target_table(target, target_zone, target_table, select_sql, reads_iceberg)
    staging_table = f"__staging_{target_table}"
    # Idempotency under retry: drop any staging table left behind from
    # a prior attempt that failed between `INSERT INTO staging` and
    # `EXCHANGE TABLES`. `EXCHANGE TABLES` would otherwise refuse to
    # run if the staging table is already present in `target_zone`.
    _ch_exec(target, f"DROP TABLE IF EXISTS {target_zone}.`{staging_table}`")
    _ch_exec(
        target,
        _reading(
            reads_iceberg,
            f"CREATE TABLE {target_zone}.`{staging_table}` "
            f"ENGINE = MergeTree ORDER BY tuple() AS {select_sql} LIMIT 0",
        ),
    )
    _ch_exec(
        target,
        _reading(reads_iceberg, f"INSERT INTO {target_zone}.`{staging_table}` {select_sql}"),
    )
    # ClickHouse `EXCHANGE TABLES` is the atomic-swap primitive: both
    # tables must exist in the same database, and the swap is a single
    # mutation step (no transactional gap where readers see a
    # half-empty target).
    _ch_exec(
        target,
        f"EXCHANGE TABLES {target_zone}.`{target_table}` "
        f"AND {target_zone}.`{staging_table}`",
    )
    _ch_exec(target, f"DROP TABLE {target_zone}.`{staging_table}`")
    after = _ch_query_json(target, f"SELECT count() AS n FROM {target_zone}.`{target_table}`")
    return int(after[0]["n"])


def _format_op_error(pipeline_id: str, phase: str, exc: Exception) -> str:
    """Format an unexpected execution error for `context.log.error(...)`
    (`BLD-26` / `LH-BLD-15-03` finding 1).

    Dagster's `ExecutionStepFailureEvent` keeps the exception inside
    `failureMetadata` while `MessageEvent.message` only says
    `"Execution of step '...' failed."`. Logging this sanitized, bounded line
    before re-raising surfaces ClickHouse SQL errors (such as `throwIf(...)`)
    in `GET /api/pipelines/{id}/runs/{runId}/logs` while keeping the exception
    retryable and keeping `BLD-8`'s summary callout unchanged (this wording
    deliberately does not match `config rejected:` / `refused:`).
    """
    detail = _sanitize_error_text(str(exc))
    if isinstance(exc, requests.HTTPError) and phase in ("prepare", "commit"):
        resp = getattr(exc, "response", None)
        raw_body = getattr(resp, "text", None) if resp is not None else None
        if isinstance(raw_body, str) and raw_body.strip():
            body = _sanitize_error_text(raw_body)
            if body and body not in detail:
                detail = _sanitize_error_text(f"{detail}: {body}" if detail else body)
    if not detail:
        detail = type(exc).__name__
    return f"authored pipeline {pipeline_id!r} failed during {phase} ({type(exc).__name__}): {detail}"


def _op_for_pipeline(pipeline: dict[str, Any]) -> Any:
    # BLD-19: read a NORMALISED copy of the definition. The op's source tags
    # (`reads`/`writes`) and its body below all come from this one copy, so a
    # legacy `gold` source or target names `serving` in the metadata, in every
    # statement the op sends and in the asset materialization it logs. The
    # stored row is not mutated: this is a read-time normalisation of the zone
    # spelling, not a rewrite of the pipeline.
    definition = dict(pipeline["definition"])
    definition["sourceZone"] = _canonical_clickhouse_zone(definition.get("sourceZone", ""))
    definition["targetZone"] = _canonical_clickhouse_zone(definition.get("targetZone", ""))
    inputs = definition.get("inputs")
    if isinstance(inputs, list):
        definition["inputs"] = [
            (
                {**input_, "zone": _canonical_clickhouse_zone(input_.get("zone", ""))}
                if isinstance(input_, dict)
                else input_
            )
            for input_ in inputs
        ]
    pid = pipeline["id"]
    safe_name = _dagster_safe_name(pid)

    # Plan 1c (R2, day-1): each authored pipeline carries a per-row
    # `maxRetries` cap (`lakehouse-store::AuthoredDefinition.max_retries`,
    # `0051_pipeline_max_retries.sql`). Override ONLY the count of
    # `op_metadata.DEFAULT_RETRY_POLICY` — keep its `delay`, `backoff`,
    # and `jitter` so a synchronised retry storm across all authored
    # pipelines cannot return. An absent `maxRetries` (a future
    # caller that has not read the new key) resolves to 2 here, the
    # same value the migration's `DEFAULT 2` would have inserted at
    # the row's storage layer.
    base_retry = op_metadata.DEFAULT_RETRY_POLICY
    per_pipeline_retry = RetryPolicy(
        max_retries=int(definition.get("maxRetries", base_retry.max_retries)),
        delay=base_retry.delay,
        backoff=base_retry.backoff,
        jitter=base_retry.jitter,
    )

    @op(
        name=f"authored_{safe_name}",
        retry_policy=per_pipeline_retry,
        # BLD-12: `POST /api/pipelines/{id}/trigger` with `fullRefresh: true`
        # launches with `{"ops": {"authored_<safe id>": {"config":
        # {"full_refresh": true}}}}`; the Rust route and this helper use the
        # same `_dagster_safe_name` rule, so the key resolves to THIS op.
        config_schema={
            "full_refresh": Field(bool, default_value=False, is_required=False)
        },
        tags=op_metadata.source_metadata(
            "dispar_orchestrate/authored_factory.py::_op_for_pipeline",
            reads=[
                ", ".join(
                    f"ClickHouse {i.get('zone')}.{i.get('table')}"
                    for i in definition.get("inputs", [])
                )
                or f"ClickHouse {definition.get('sourceZone')}.{definition.get('sourceTable')}"
            ],
            writes=[f"ClickHouse {definition.get('targetZone')}.{definition.get('targetTable')}"],
        ),
    )
    def _run(context) -> dict[str, Any]:
        def _fail_no_retry(message: str, cause: BaseException | None = None) -> NoReturn:
            # PR #764 CI fix: Dagster's `ExecutionStepFailureEvent` stores
            # `Failure.description` in `failureMetadata`, while its
            # `MessageEvent.message` is only `Execution of step "..." failed.`.
            # Log the refusal sentence at ERROR level first so the console log
            # viewer (`GET /api/pipelines/{id}/runs/{runId}/logs`, which reads
            # `MessageEvent`s) and `g7` show why the run was refused.
            context.log.error(message)
            err = Failure(description=message, allow_retries=False)
            if cause is not None:
                raise err from cause
            raise err

        # PART D boundary: config-shaped failures raised by this module's
        # own authored-pipeline guard (`AuthoredJobError`, a `RuntimeError`
        # subclass) are wrapped in `Failure(allow_retries=False)` here so
        # `DEFAULT_RETRY_POLICY` does not burn 60s on a config that will not
        # change between attempts. The transform grammar is the API's now
        # (BLD-1 part 1 / D14), so there is no `TransformError` to catch. `SchemaDriftError` from `bronze_catalog.py` does
        # NOT reach this body (the `_ensure_target_table` path uses
        # `_ch_exec` directly, not `_assert_or_create_all`), so it is
        # not in the wrap tuple -- a SchemaDriftError raised elsewhere
        # would still propagate retryably as it always has. Runtime
        # errors from `_write_clickhouse_table` /
        # `requests.RequestException` from any future network call are
        # not in this tuple and propagate retryably, as the retry
        # policy intends.
        try:
            source_zone = definition["sourceZone"]
            # BLD-7 / decision 3: a connector means the data came from that
            # connector's Bronze table, and the run reads `sourceZone.
            # sourceTable` exactly as any other Bronze pipeline does. A row
            # whose connector sits on a non-Bronze source cannot run: there
            # is no direct source read (`DEC-15`). Kept deliberately narrow
            # so every row the API accepts today keeps running unchanged.
            if definition.get("connectorId") and source_zone != "bronze":
                raise AuthoredJobError(CONNECTOR_SOURCE_NOT_BRONZE_REASON)

            target_zone = definition["targetZone"]
            target_table = definition["targetTable"]
            # BLD-1 part 1 / D14: this module formats the target itself, so it
            # checks the two names it interpolates. The source is a
            # `SELECT` the API compiled, so there is no source identifier here
            # to format.
            for ident, field in (
                (source_zone, "sourceZone"),
                (target_zone, "targetZone"),
                (target_table, "targetTable"),
            ):
                if not _is_safe_ch_identifier(ident):
                    raise AuthoredJobError(
                        f"unsafe ClickHouse identifier in {field!r}: {ident!r}"
                    )
            # BLD-3 / D4: Bronze is written by ingestion, never by a
            # pipeline. Accepting a `bronze` target here would run
            # `CREATE DATABASE IF NOT EXISTS bronze` in ClickHouse and
            # fill a MergeTree table that is not Bronze (it is not
            # Iceberg, it is not in the catalog, nothing reads it) --
            # a silent wrong answer. Refused here, in the API on
            # create/update/restore and in the assistant's
            # `create_pipeline` schema, with this same wording. A stored
            # pipeline that predates the refusal now fails its run with
            # this message instead of writing somewhere meaningless.
            if target_zone == "bronze":
                raise AuthoredJobError(BRONZE_TARGET_REFUSED_REASON)
        except AuthoredJobError as exc:
            _fail_no_retry(f"authored pipeline {pipeline['id']!r} config rejected: {exc}", exc)

        ch = ClickHouseTarget.from_env()
        cfg = AuthoredPipelineConfig.from_env()
        # BLD-1 part 1 / D4 and D14: this module builds no SQL. The API
        # compiles the stored definition and rewrites it as the pipeline's
        # recorded author; only that text is written, and `readsIceberg`
        # decides whether every statement that reads it carries the catalog
        # database's setting. A refusal (no author, or a definition the rules
        # refuse) is not retried: the same pipeline asked again minutes later
        # gets the same answer. A transport failure propagates, so it stays
        # retryable exactly as it always was.
        try:
            run = _compiled_sql(cfg, pipeline["id"])
        except AuthoredEnforceRefused as exc:
            _fail_no_retry(f"authored pipeline {pipeline['id']!r} refused: {exc}", exc)
        except module_gate.ModuleDisabledError as exc:
            # `ADM-5 Opus review fix (B2)`: pipelines is switched off on this
            # installation. Log once and return a clean skip (no Failure, no
            # retry, no ClickHouse statement).
            module_gate.log_module_disabled_once(exc.feature, exc.path, context.log)
            return {"rows": 0, "skipped_verbs": ["module_disabled"]}
        except Exception as exc:
            # BLD-26 (LH-BLD-15-03 finding 1): log the error into Dagster's
            # MessageEvent stream so `/runs/{runId}/logs` shows why the attempt
            # failed, then re-raise unchanged so Dagster retries stay active.
            context.log.error(_format_op_error(pipeline["id"], "compile", exc))
            raise
        # BLD-22 / LH-EXTRA-16: trust the live target returned by
        # `compile_pipeline` over the target captured at code-location load
        # time. When running from a last-known-good cached catalog after an
        # edit changed the target table, redirecting safely to the live target
        # guarantees new SQL is NEVER written into an old/wrong table.
        if run.target_zone is not None and run.target_table is not None:
            cached_canonical = (_canonical_clickhouse_zone(target_zone), target_table)
            live_canonical = (_canonical_clickhouse_zone(run.target_zone), run.target_table)
            if live_canonical != cached_canonical:
                context.log.warning(
                    "authored pipeline %r target changed since code-location load "
                    "(cached=%s.%s, live=%s.%s); redirecting write to live target",
                    pipeline["id"],
                    target_zone,
                    target_table,
                    run.target_zone,
                    run.target_table,
                )
            target_zone = run.target_zone
            target_table = run.target_table
        # BLD-17 S1-T9/P6: stage every table first — the output with its own
        # materialization config, each published step as a full rebuild (P17)
        # — then ask the API once, then commit output first. Nothing staged is
        # visible to a reader, and on a first run the live table does not
        # exist yet (F4).
        #
        # BLD-22 review fix (SHOULD-FIX S1): apply live incremental settings
        # returned by `compile_pipeline` over the cached `definition` so a job
        # loaded from a cached catalog never applies stale merge/partition
        # rules to newly compiled SQL.
        prepared: list[PreparedWrite] = []
        cached_payload = {
            # The runnable payload carries `kind` at the TOP level
            # (RunnablePipeline.kind) and the materialization fields on
            # `definition`. Merge them so a legacy definition dict that
            # has no `kind` still runs as the full rebuild it always did.
            **definition,
            "kind": pipeline.get("kind", definition.get("kind")),
        }
        live_payload = dict(cached_payload)
        if run.kind is not None:
            live_payload["kind"] = run.kind
        if run.incremental_column is not None or run.incremental_column_present:
            live_payload["incrementalColumn"] = run.incremental_column
        if run.incremental_strategy is not None:
            live_payload["incrementalStrategy"] = run.incremental_strategy
        if run.partition_granularity is not None:
            live_payload["partitionGranularity"] = run.partition_granularity
        if run.lookback_hours is not None:
            live_payload["lookbackHours"] = run.lookback_hours
        full_refresh = bool(context.op_config.get("full_refresh", False))
        cached_config = IncrementalConfig.from_payload(cached_payload, full_refresh)
        output_config = IncrementalConfig.from_payload(live_payload, full_refresh)
        if output_config != cached_config:
            context.log.warning(
                "authored pipeline %r incremental config changed since code-location load "
                "(cached=%r, live=%r); applying live incremental config",
                pipeline["id"],
                cached_config,
                output_config,
            )
        try:
            prepared.append(
                prepare_write(
                    ch,
                    target_zone,
                    target_table,
                    run.sql,
                    run.reads_iceberg,
                    output_config,
                )
            )
            for published_step in run.published:
                prepared.append(
                    prepare_write(
                        ch,
                        published_step.zone,
                        published_step.table,
                        published_step.sql,
                        published_step.reads_iceberg,
                        IncrementalConfig("batch", None, "append", "day", 0),
                    )
                )
        except AuthoredJobError as exc:
            for prepared_write in prepared:
                abort_write(ch, prepared_write)
            _fail_no_retry(f"authored pipeline {pipeline['id']!r} config rejected: {exc}", exc)
        except BaseException as exc:
            # BLD-26 (LH-BLD-15-03 finding 1): log before aborting/re-raising
            # so ClickHouse SQL errors (e.g. `throwIf(...)`) appear in Dagster
            # run logs even if cleanup also fails; exception stays retryable.
            if isinstance(exc, Exception):
                context.log.error(_format_op_error(pipeline["id"], "prepare", exc))
            for prepared_write in prepared:
                abort_write(ch, prepared_write)
            raise
        # BLD-17 D5/P13: one check after every table is staged. A refusal
        # aborts all of them and fails without a retry (P14): the same rows
        # would give the same answer.
        try:
            reason = _publish_check(cfg, pipeline["id"], context.run_id, prepared)
        except AuthoredEnforceRefused as exc:
            for prepared_write in prepared:
                abort_write(ch, prepared_write)
            _fail_no_retry(f"authored pipeline {pipeline['id']!r} not published: {exc}", exc)
        except module_gate.ModuleDisabledError as exc:
            # `ADM-5 Opus review fix (B2)`: pipelines was switched off while
            # this run was staging. Drop every staging table and return the
            # same clean skip as the compile call, not a retryable failure.
            for prepared_write in prepared:
                abort_write(ch, prepared_write)
            module_gate.log_module_disabled_once(exc.feature, exc.path, context.log)
            return {"rows": 0, "skipped_verbs": ["module_disabled"]}
        except BaseException as exc:
            if isinstance(exc, Exception):
                context.log.error(_format_op_error(pipeline["id"], "publish-check", exc))
            for prepared_write in prepared:
                abort_write(ch, prepared_write)
            raise
        if reason is not None:
            for prepared_write in prepared:
                abort_write(ch, prepared_write)
            _fail_no_retry(f"authored pipeline {pipeline['id']!r} not published: {reason}")
        # The commits: one per table, output first (P6). ClickHouse has no
        # multi-table transaction, so a crash between two commits can leave
        # one table new and another old — P6's documented limit, not a bug
        # this op can close.
        committed: list[tuple[PreparedWrite, Any]] = []
        for index, prepared_write in enumerate(prepared):
            try:
                committed.append((prepared_write, commit_write(ch, prepared_write)))
            except BaseException as exc:
                if isinstance(exc, Exception):
                    context.log.error(_format_op_error(pipeline["id"], "commit", exc))
                for rest in prepared[index + 1 :]:
                    abort_write(ch, rest)
                raise
        written = committed[0][1].rows

        if definition.get("fbicEnabled"):
            context.log.info(FBIC_UNSUPPORTED_REASON)
            skipped_verbs = [FBIC_UNSUPPORTED_REASON]
        else:
            skipped_verbs = []

        # One materialization per table the run published (BLD-17 P8), and the
        # Iceberg sync ask after each commit (DATA-66/P17); a run that was not
        # published logs none. The sync helper never raises, so a lost ask
        # cannot fail a write that already committed.
        for prepared_write, materialization in committed:
            context.log_event(
                AssetMaterialization(
                    asset_key=f"{prepared_write.zone}.{prepared_write.table}",
                    metadata={"rows": materialization.rows, **materialization.metadata()},
                )
            )
            request_iceberg_sync(prepared_write.zone, prepared_write.table, context.log)
        return {"rows": written, "skipped_verbs": skipped_verbs}

    return _run


def build_authored_job(pipeline: dict[str, Any]) -> Any:
    op_fn = _op_for_pipeline(pipeline)
    safe_name = _dagster_safe_name(pipeline["id"])

    # The `dagster/max_runtime` tag is what run monitoring enforces: a run
    # whose process died is cancelled and failed by the daemon, so it does
    # not hold a run-queue slot forever (`OPS-35`).
    # `ingest_factory.py` says why it is a tag and not
    # `run_monitoring.max_runtime_seconds`.
    # `job_tags` adds the `lakehouse/serial` tag only for the jobs on
    # `SERIAL_JOB_NAMES`; `OPS-37` decision 1 fixes that list at the five
    # jobs it names and an authored job is not one of them, so an authored
    # job carries the run-limit tag only. That is a scope choice, not a
    # claim the runs are safe to overlap: an authored pipeline writes a
    # fixed `targetZone.targetTable` (`_op_for_pipeline`), so two runs of
    # the same `authored__<name>` would write the same rows. Widening the
    # list to `authored__*` is a follow-up idea for the planner.
    @job(name=f"authored__{safe_name}", tags=job_tags(f"authored__{safe_name}", RUN_LIMIT_ENV, DEFAULT_RUN_LIMIT_SECONDS))
    def _authored_job() -> None:
        op_fn()

    return _authored_job


def _is_five_field_cron(schedule: Any) -> bool:
    return isinstance(schedule, str) and len(schedule.split()) == 5


def build_authored_schedule(pipeline: dict[str, Any], authored_job: Any) -> ScheduleDefinition | None:
    """The pipeline's schedule, or `None` when it has no cron (`"manual"`,
    `"On demand"`, ...) or its cron is one Dagster refuses. A refused cron
    is logged and skipped rather than raised: one bad row must not take
    down every job in this code location."""
    # BLD-2 D3: A target lag (either kind) replaces the cron schedule while it is set.
    # The schedule string stays stored, so clearing the target lag restores the schedule (AC8).
    if pipeline.get("targetLag") is not None:
        return None
    cron = pipeline.get("schedule")
    if not _is_five_field_cron(cron):
        return None
    # `default_status` follows the pipeline: RUNNING for `ready` (the
    # author set this schedule to have it fire), STOPPED for `paused`.
    status = (
        DefaultScheduleStatus.RUNNING
        if pipeline.get("status") == "ready"
        else DefaultScheduleStatus.STOPPED
    )
    try:
        return ScheduleDefinition(
            name=f"{authored_job.name}_schedule",
            cron_schedule=cron,
            job=authored_job,
            default_status=status,
        )
    except Exception as exc:  # noqa: BLE001 -- see the docstring
        print(
            f"WARNING: dispar_orchestrate.authored_factory: pipeline {pipeline.get('id')!r} "
            f"has a schedule Dagster refused ({type(exc).__name__}); building its job "
            "without a schedule"
        )
        return None


def build_authored_definitions(
    cfg: AuthoredPipelineConfig | None = None,
) -> tuple[
    list[Any],
    list[ScheduleDefinition],
    list[tuple[dict[str, Any], Any]],
]:
    """Every authored job, schedule, and (pipeline, job) tuple needed by the
    sensor builder, from ONE fetch of `/api/pipelines/runnable`, so the
    three lists can never describe different sets of pipelines.

    The `[(pipeline, job), ...]` half is what `build_authored_dependency_sensors`
    now consumes: the sensor body MUST use the SAME `JobDefinition` the
    code location's job list holds — building the job twice (once for
    `jobs`, once inside the sensor builder) produced two `JobDefinition`s
    with the same name, which `Dagster 1.13.20` refuses with
    `DagsterInvalidDefinitionError: Duplicate job definition found` and
    takes the whole code location load down with it (#55, F1.1 BLOCKER).

    The 3-tuple shape is the deliberate successor to the previous
    2-tuple shape (`(jobs, schedules)`). `build_authored_jobs` (HEAD's
    `... [0]`) keeps the 2-tuple contract by mapping to `[0]` of the new
    return; the old `test_jobs_and_schedules_come_from_one_fetch` test
    moves its asserts to `(jobs, schedules) == defs[0], defs[1]` and gains
    a fresh `(pipeline, job)` assert for the third element.

    Returns `(jobs, schedules, deps)` — `deps` is the sensor builder's
    input. With `PIPELINE_RUN_TOKEN` unset the fetch is a no-op and the
    three lists are empty."""
    cfg = cfg or AuthoredPipelineConfig.from_env()
    jobs: list[Any] = []
    schedules: list[ScheduleDefinition] = []
    deps: list[tuple[dict[str, Any], Any]] = []
    for pipeline in _fetch_authored_pipelines(cfg):
        authored_job = build_authored_job(pipeline)
        jobs.append(authored_job)
        schedule = build_authored_schedule(pipeline, authored_job)
        if schedule is not None:
            schedules.append(schedule)
        deps.append((pipeline, authored_job))
    return jobs, schedules, deps


def build_authored_jobs(cfg: AuthoredPipelineConfig | None = None) -> list[Any]:
    return build_authored_definitions(cfg)[0]


DAGSTER_REPO = "__repository__"
DAGSTER_LOCATION = "dispar_orchestrate.definitions"


def _upstream_job_name(upstream_id: str) -> str:
    """Map an upstream id to its Dagster job name: authored ids become
    `authored__<safe_id>`, while Dagster-native ids (like `ingest_job` or
    `file_ingest_job`) are used verbatim."""
    return (
        f"authored__{_dagster_safe_name(upstream_id)}"
        if upstream_id.startswith("pl-")
        else upstream_id
    )


# ── BLD-4 / D1 + DATA-19 / D1: a load triggers only the pipelines it fed ──

# Where a load's run config says which table it wrote:
# `ops.ingest_uploaded_file.config.bronze_table_name`, exactly the shape
# `routes::uploads::run_config` launches `file_ingest_job` with. The op
# NAME is the key, not the job name, so a rename of the job would not
# silently change the filter into a match-nothing one.
FILE_INGEST_OP_CONFIG = ("ops", "ingest_uploaded_file", "config", "bronze_table_name")

# BLD-37: the run tag `POST /api/uploads/{id}/ingest` stamps on the
# `file_ingest_job` run (`routes::uploads::RUN_DOWNSTREAM_TAG`). The upload
# form's Review step defaults ON; `"false"` means this load must not start the
# downstream pipelines. An absent tag (older runs, other launchers) means ON,
# preserving the existing cascade.
RUN_DOWNSTREAM_TAG = "lakehouse/run-downstream"

# The other per-table upstream: `ingest_factory.py`'s ONE static job, named
# `ingest_job` (`ingest_factory.ingest_job`), which every connector's load
# runs through (`{"ops": {"run_ingest": {"config": {"connector_id": ...}}}}`
# from `routes/connectors.rs`, plus an optional `object`/`action` for a run
# of one table). There is no `JOB_NAME` constant in `ingest_factory` to
# import -- `file_ingest.JOB_NAME` is the one that exists -- so the name
# lives here, and `TestIngestUpstreamIsFilteredByTable` pins it against
# `ingest_factory.ingest_job.name` so a rename there cannot silently turn
# this filter into a match-nothing one.
INGEST_JOB = "ingest_job"


@dataclass(frozen=True)
class _PerTableUpstream:
    """How one per-table upstream loads Bronze, in the words a `SkipReason`
    needs for it (D4).

    The two upstreams do not load a table the same way, so the reason for
    "this chain cannot be triggered" and for "the chain is waiting" is
    written once here per job rather than duplicated at the two skip sites.
    `loads` names what the job writes, `trigger` what one run of it is
    called, and `window` what the scan window counts.
    """

    loads: str
    trigger: str
    window: str


_PER_TABLE_UPSTREAMS: dict[str, _PerTableUpstream] = {
    FILE_INGEST_JOB: _PerTableUpstream(
        loads="loads uploaded files into bronze tables",
        trigger="upload",
        window="runs",
    ),
    INGEST_JOB: _PerTableUpstream(
        loads="loads every selected object of one connector into bronze tables",
        trigger="connector load",
        window="loads",
    ),
}

# How many recent loads one tick looks at when it has to find the newest
# one that loaded THIS pipeline's table -- for `file_ingest_job` the newest
# SUCCESS runs, for `ingest_job` the newest materializations of the one
# Bronze asset key. ONE window, not one per job (`AGENTS.md` rule 4): two
# constants with the same value drift. It is bounded for the same reason
# `MAX_DEPENDS_ON` is: a per-tick scan over an unbounded history would grow
# with every load anyone ever made. It is a window, not a cap on what
# triggers the chain -- a table whose newest load is older than the window
# simply waits for its next load, and the SkipReason says exactly that.
PER_TABLE_UPSTREAM_SCAN_LIMIT = 20


def _bronze_asset_key(table: str) -> AssetKey:
    """The asset key `ingest_factory` logs for a Bronze table.

    `AssetMaterialization(asset_key="bronze.<target>")` parses the string
    the way `AssetKey.__init__` does -- on the PERIOD -- so it is the
    TWO-component key `["bronze", "<target>"]`, not the one-component
    `["bronze.<target>"]`. Proven against the real classes in
    `TestIngestMaterializationKeyTest`; building the one-component key here
    would match nothing and every chain would wait forever, which is the
    failure this docstring exists to prevent.
    """
    return AssetKey(["bronze", table])


def _run_config_value(run: Any, path: tuple[str, ...]) -> str | None:
    """The string at `path` inside a run's `run_config`, or `None`.

    `DagsterRun.run_config` is the run's RESOLVED config, so a launch's
    `{"ops": {"ingest_uploaded_file": {"config": {...}}}}` comes back with
    the same shape and its op entries merged with the op's own defaults --
    which is why the launch needs no extra tag for this to be readable
    (`DATA-19` plan D1). Anything that is not that shape -- a run launched
    without a config, a config whose shape Dagster rewrote -- answers
    `None`, and the caller treats that as "this run is not about our
    table", never as a match.
    """
    value: Any = getattr(run, "run_config", None)
    for key in path:
        if not isinstance(value, dict) or key not in value:
            return None
        value = value[key]
    return value if isinstance(value, str) and value else None


def _record_runs_downstream(record: Any) -> bool:
    """Whether a `file_ingest_job` root opted into its downstream cascade
    (BLD-37). Only the explicit `"false"` tag turns it off; absent (legacy
    runs) or `"true"` keeps today's behaviour."""
    run = getattr(record, "dagster_run", record)
    tags = getattr(run, "tags", None) or {}
    return tags.get(RUN_DOWNSTREAM_TAG, "true") != "false"


def _latest_record_for_table(records: Sequence[Any], table: str) -> Any | None:
    """The newest of `records` whose run loaded `table`, or `None`.

    `instance.get_run_records` returns the run storage's default order --
    the `runs.id` column descending, an autoincrement integer, so newest
    first on every storage this build runs on -- and this is the first
    match. An empty `table` matches nothing: a pipeline whose source zone
    is not `bronze` has no Bronze table to filter on, and fail-closed
    here means its chain waits with an honest reason instead of firing on
    every upload of every table.
    """
    if not table:
        return None
    for record in records:
        if _run_config_value(record.dagster_run, FILE_INGEST_OP_CONFIG) == table:
            return record
    return None


def _per_table_upstream_skip(
    upstream_id: str, bronze_table: str | None, source_label: str
) -> str:
    """D4: why a per-table upstream is not fresh for THIS pipeline, in words
    that name the table (the same discipline `DATA-19`'s reasons follow).

    Two causes, and they are not the same fact: the pipeline reads no Bronze
    table at all, so this job can never trigger it; or the job has not
    loaded the pipeline's own table inside the scan window, so what happened
    was a load of some OTHER table. Naming the table is what makes the
    second one legible -- "waiting on ingest_job" alone reads as "no load has
    run yet" when the real answer is "other tables' loads have, twice".
    """
    upstream = _PER_TABLE_UPSTREAMS[upstream_id]
    if not bronze_table:
        return (
            f"upstream {upstream_id!r} {upstream.loads} and this pipeline reads "
            f"{source_label}, so no {upstream.trigger} can trigger it"
        )
    return (
        f"upstream {upstream_id!r} has no SUCCESS run that loaded {bronze_table!r} in its "
        f"last {PER_TABLE_UPSTREAM_SCAN_LIMIT} {upstream.window}; a load of another "
        "table never triggers this pipeline"
    )


def _latest_record_for_ingest_table(instance: Any, table: str) -> Any | None:
    """The newest SUCCESS run of `ingest_job` that materialized `table`, or
    `None` (BLD-4 / D1).

    `ingest_job` is ONE job for every connector and loads EVERY selected
    object of that connector in one run, so its run config names the
    `connector_id` and not the tables (`DATA-19`'s config filter does not
    carry over). What DOES name the table is the materialization each loaded
    object logs inside the run that loaded it --
    `ingest_factory.ingest_source_object`'s `AssetMaterialization(asset_key=f"bronze.
    {target}")`, where `target` is `obj['target']`.

    Two bounded calls, joined on `run_id` -- neither one alone can answer the
    question (verified in the plan's section 5.1):

    1. `instance.fetch_materializations` on the one asset key, newest first.
       It filters by asset key only: `AssetRecordsFilter` has no `job_name`
       and no status, and the per-event `get_event_records` twin is
       deprecated in `dagster==1.13.20` ("Use fetch_materializations
       instead").
    2. `instance.get_run_records` keyed on the materializations' `run_ids`
       with `statuses=[DagsterRunStatus.SUCCESS]` (BLD-4 review R1 BLOCKER 1),
       which is where the RUN's status and `end_time` live. A materialization
       logged by a step whose run later FAILED is still in the event log --
       the log is append-only per step -- so the event alone is NOT evidence
       of a load this chain may follow; only the run's own record is.

    An empty `table` matches nothing: a pipeline whose source zone is not
    `bronze` has no Bronze table to filter on, and fail-closed here means its
    chain waits with an honest reason instead of firing on every connector
    load in the deployment.
    """
    if not table:
        return None
    materializations = instance.fetch_materializations(
        _bronze_asset_key(table), limit=PER_TABLE_UPSTREAM_SCAN_LIMIT
    )
    if not materializations.records:
        return None
    # BLD-4 review R1 BLOCKER 1: key the run lookup on the materializations
    # so loads of other tables do not push this table's run out of the window.
    success_records = instance.get_run_records(
        filters=RunsFilter(
            run_ids=[m.run_id for m in materializations.records],
            statuses=[DagsterRunStatus.SUCCESS],
        ),
        limit=PER_TABLE_UPSTREAM_SCAN_LIMIT,
    )
    # The run records are the run-side of the join: one dict lookup per
    # materialization, no per-run instance call.
    success_by_run_id = {record.dagster_run.run_id: record for record in success_records}
    # `fetch_materializations` is newest first, so the first record whose run
    # SUCCEEDED is the newest load of this table the chain may follow.
    for materialization in materializations.records:
        if materialization.run_id in success_by_run_id:
            return success_by_run_id[materialization.run_id]
    return None


AUTHORED_DEPENDENCY_SENSOR_NAME = "authored_dependency_sensor"
AUTHORED_LAG_SENSOR_NAME = "authored_lag_sensor"
TRIGGER_TAG = "lakehouse/trigger"
LAG_TRIGGER_TAG = TRIGGER_TAG
LAG_TRIGGER_VALUE = "lag"
DEPENDENCY_TRIGGER_VALUE = "dependency"
LAG_BATCH_TIMEOUT_SECONDS = 25
TRIGGERS_FETCH_TIMEOUT_SECONDS = 15
TRIGGER_CHECKS_TIMEOUT_SECONDS = 10
TRIGGER_CHECKS_CHUNK_SIZE = 5000
_DEPENDENCY_CURSOR_OVERLAP_SECONDS = 5.0


def _log_warning(context: Any, message: str) -> None:
    logger = getattr(context, "log", None)
    if logger is not None and hasattr(logger, "warning"):
        logger.warning(message)
    else:
        print(f"WARNING: dispar_orchestrate.authored_factory: {message}")


def _fetch_runnable_triggers(cfg: AuthoredPipelineConfig) -> list[dict[str, Any]]:
    """Fetch slim live trigger metadata for all `status = 'ready'` authored
    pipelines via `GET /api/pipelines/runnable/triggers` (`BLD-24` D4b).

    Paused and draft pipelines are excluded live in SQL, so pausing or resuming
    a pipeline takes effect on the next sensor tick without a code-location
    reload. Raises `requests.RequestException` or `ValueError` on failure so
    the calling sensor can log and skip the tick cleanly.
    """
    resp = requests.get(
        f"{cfg.api_url}/api/pipelines/runnable/triggers",
        headers=_headers(cfg),
        timeout=TRIGGERS_FETCH_TIMEOUT_SECONDS,
    )
    if module_gate.response_is_module_disabled(resp):
        raise module_gate.ModuleDisabledError(
            "pipelines", "/api/pipelines/runnable/triggers"
        )
    resp.raise_for_status()
    body = resp.json()
    if not isinstance(body, dict) or not isinstance(body.get("pipelines"), list):
        raise ValueError("GET /api/pipelines/runnable/triggers returned unexpected payload shape")
    return [entry for entry in body["pipelines"] if isinstance(entry, dict)]


def _post_trigger_checks(
    cfg: AuthoredPipelineConfig,
    checks: list[dict[str, Any]],
    context: Any = None,
) -> bool:
    """Best-effort batched telemetry post to
    `POST /api/pipelines/runnable/trigger-checks` (`BLD-24` D4b).

    Never raises and never blocks `RunRequest` emission: if the API is briefly
    unreachable, logs a warning and returns `False`.
    """
    if not checks or not cfg.run_token:
        return True
    url = f"{cfg.api_url}/api/pipelines/runnable/trigger-checks"
    ok = True
    for start in range(0, len(checks), TRIGGER_CHECKS_CHUNK_SIZE):
        chunk = checks[start : start + TRIGGER_CHECKS_CHUNK_SIZE]
        try:
            resp = requests.post(
                url,
                headers=_headers(cfg),
                json={"checks": chunk},
                timeout=TRIGGER_CHECKS_TIMEOUT_SECONDS,
            )
            if module_gate.response_is_module_disabled(resp):
                module_gate.log_module_disabled_once(
                    "pipelines",
                    "/api/pipelines/runnable/trigger-checks",
                    getattr(context, "log", None) if context is not None else None,
                )
                continue
            resp.raise_for_status()
        except requests.RequestException as exc:
            _log_warning(
                context,
                f"Failed posting {len(chunk)} trigger-check record(s) to {url}: {exc}",
            )
            ok = False
    return ok


def _pipeline_bronze_source(pipeline: dict[str, Any]) -> tuple[str | None, str]:
    """Return `(bronze_table, source_label)` from either a slim trigger row
    (`GET /api/pipelines/runnable/triggers`) or a full `RunnablePipeline` dict
    with a nested `definition` object."""
    definition = pipeline.get("definition")
    defn = definition if isinstance(definition, dict) else {}
    source_zone = defn.get("sourceZone") or pipeline.get("sourceZone") or pipeline.get("source_zone")
    source_table = (
        defn.get("sourceTable") or pipeline.get("sourceTable") or pipeline.get("source_table")
    )
    if not source_zone or not source_table:
        inputs = defn.get("inputs") if isinstance(defn.get("inputs"), list) else pipeline.get("inputs")
        if isinstance(inputs, list) and inputs and isinstance(inputs[0], dict):
            source_zone = source_zone or inputs[0].get("zone")
            source_table = source_table or inputs[0].get("table")
    bronze_table = str(source_table) if source_zone == "bronze" and source_table else None
    source_label = (
        f"{source_zone}.{source_table}"
        if source_zone and source_table
        else "a source that names no bronze table"
    )
    return bronze_table, source_label


def _dependency_cursor(raw: str | None) -> float | None:
    """Parse the consolidated dependency sensor's JSON cursor `{"floor": float}`.
    Returns `None` when absent or unparseable so the first tick initializes the
    cutover floor without replaying historical runs."""
    if not raw:
        return None
    try:
        parsed = json.loads(raw)
        if isinstance(parsed, dict) and "floor" in parsed:
            return float(parsed["floor"])
    except (ValueError, TypeError):
        return None
    return None


def _record_end_time(record: Any) -> float:
    end_time = getattr(record, "end_time", None)
    if end_time is not None:
        return float(end_time)
    update_ts = getattr(record, "update_timestamp", None)
    if update_ts is not None:
        return float(update_ts)
    return 0.0


def build_authored_dependency_sensor(
    jobs: list[Any],
    cfg: AuthoredPipelineConfig | None = None,
) -> Any:
    """BLD-24 D4b (`LH-EXTRA-16`): ONE consolidated polling Dagster sensor
    replacing per-pipeline `authored__<id>_after` `run_status_sensor`s so
    sensor daemon work stays `O(1)` regardless of fleet size.

    - `minimum_interval_seconds=30`: matches `authored_lag_sensor` and
      `authored_chain_sensor`.
    - `default_status=DefaultSensorStatus.RUNNING`: the single shared sensor
      must run automatically at startup without manual toggling; pausing or
      resuming individual pipelines takes effect live on the next tick via
      `GET /api/pipelines/runnable/triggers` (`status = 'ready'`).
    - Single global `SUCCESS` query per tick: calls
      `instance.get_run_records(RunsFilter(statuses=[SUCCESS], updated_after=floor))`
      ONCE per tick and evaluates only candidate pipelines whose upstream
      succeeded, preserving exact ALL-semantics, `file_ingest_job` /
      `ingest_job` per-table filtering, and BLD-14 chain handoff.
    - Security invariant (`BLD-2` R1 BLOCKER 2): verifies EVERY target job name
      against the loaded authored jobs allowlist `{job.name: job}` before
      emitting a `RunRequest`.
    - Never mixes `RunRequest` and `SkipReason` in one tick (`Dagster` raises
      `CheckError` if both are yielded).
    - Records per-pipeline tick summaries to
      `POST /api/pipelines/runnable/trigger-checks` (best-effort) so
      `GET /api/pipelines/{id}/schedule-ticks` and `ops/g7` keep working.
    """
    allowed_jobs: dict[str, Any] = {}
    for job_def in jobs:
        job_name = getattr(job_def, "name", None)
        if isinstance(job_name, str) and job_name and job_name not in allowed_jobs:
            allowed_jobs[job_name] = job_def

    @sensor(
        name=AUTHORED_DEPENDENCY_SENSOR_NAME,
        jobs=list(allowed_jobs.values()),
        minimum_interval_seconds=30,
        default_status=DefaultSensorStatus.RUNNING,
        description=(
            "Consolidated dependency trigger sensor for all ready authored "
            "pipelines with non-empty dependsOn (BLD-24 D4b)."
        ),
    )
    def _authored_dependency_sensor(context: Any) -> Any:
        cfg_ = cfg or AuthoredPipelineConfig.from_env()
        if not cfg_.run_token:
            cursor = getattr(context, "cursor", None)
            if cursor != "token_unset_warned":
                _log_warning(
                    context,
                    "Dependency sensor: PIPELINE_RUN_TOKEN is unset; skipping tick",
                )
                if hasattr(context, "update_cursor"):
                    context.update_cursor("token_unset_warned")
            yield SkipReason("PIPELINE_RUN_TOKEN is unset; skipping dependency check")
            return

        now = time.time()
        floor = _dependency_cursor(getattr(context, "cursor", None))

        try:
            triggers = _fetch_runnable_triggers(cfg_)
        except module_gate.ModuleDisabledError as exc:
            module_gate.log_module_disabled_once(
                exc.feature, exc.path, getattr(context, "log", None)
            )
            yield SkipReason("pipelines is switched off on this installation; skipping tick")
            return
        except (requests.RequestException, ValueError) as exc:
            _log_warning(
                context,
                f"Dependency sensor failed fetching /api/pipelines/runnable/triggers ({exc}); skipping tick",
            )
            yield SkipReason("Dependency trigger graph unavailable; skipping tick")
            return

        eligible: list[dict[str, Any]] = [
            p
            for p in triggers
            if p.get("status") == "ready"
            and p.get("targetLag") is None
            and bool(_pipeline_depends_on(p))
            and isinstance(p.get("id"), str)
            and bool(p["id"].strip())
        ]

        if floor is None:
            # Cutover floor: initialize cursor to `now` and launch nothing on
            # the first tick so historical SUCCESS runs are never replayed.
            if hasattr(context, "update_cursor"):
                context.update_cursor(json.dumps({"floor": now}))
            init_checks = [
                {
                    "pipelineId": p["id"],
                    "sensorKind": "dependency",
                    "status": "SKIPPED",
                    "checkedAt": now,
                    "runId": None,
                    "skipReason": "authored_dependency_sensor: initialized cutover floor",
                }
                for p in eligible
            ]
            _post_trigger_checks(cfg_, init_checks, context)
            yield SkipReason("authored_dependency_sensor: initialized cutover floor")
            return

        if not eligible:
            if hasattr(context, "update_cursor"):
                context.update_cursor(
                    json.dumps({"floor": max(floor, now - _DEPENDENCY_CURSOR_OVERLAP_SECONDS)})
                )
            yield SkipReason("No active dependency pipelines")
            return

        chain_graph = reupload_chain_graph(triggers)
        first_entries = reupload_first_pipeline_entries(triggers)

        # Single global Dagster query for all SUCCESS runs since the cursor floor.
        recent_successes = context.instance.get_run_records(
            filters=RunsFilter(
                statuses=[DagsterRunStatus.SUCCESS],
                updated_after=datetime.fromtimestamp(floor, tz=timezone.utc),
            ),
        )

        # Index recent successes by job_name (newest end_time first) and
        # track which Bronze tables `file_ingest_job` loaded in this window.
        recent_by_job: dict[str, list[Any]] = {}
        recent_file_ingest_tables: set[str] = set()
        max_observed_end = floor
        for record in recent_successes:
            job_name = getattr(record.dagster_run, "job_name", None)
            if not isinstance(job_name, str) or not job_name:
                continue
            recent_by_job.setdefault(job_name, []).append(record)
            end_ts = _record_end_time(record)
            if end_ts > max_observed_end:
                max_observed_end = end_ts
            if job_name == FILE_INGEST_JOB and _record_runs_downstream(record):
                loaded_table = _run_config_value(record.dagster_run, FILE_INGEST_OP_CONFIG)
                if loaded_table:
                    recent_file_ingest_tables.add(loaded_table)
        for job_records in recent_by_job.values():
            job_records.sort(key=_record_end_time, reverse=True)

        # Per-tick caches so shared upstreams/downstreams are queried at most once.
        downstream_cache: dict[str, Any | None] = {}
        upstream_latest_cache: dict[str, Any | None] = {}
        ingest_table_cache: dict[str, Any | None] = {}
        file_ingest_window_records: list[Any] | None = None

        def _latest_downstream_for(job_name: str) -> Any | None:
            if job_name not in downstream_cache:
                recs = context.instance.get_run_records(
                    filters=RunsFilter(job_name=job_name),
                    limit=1,
                )
                downstream_cache[job_name] = recs[0] if recs else None
            return downstream_cache[job_name]

        def _latest_upstream_success(upstream_id: str, bronze_table: str | None) -> Any | None:
            if upstream_id == INGEST_JOB:
                key = bronze_table or ""
                if key not in ingest_table_cache:
                    ingest_table_cache[key] = _latest_record_for_ingest_table(
                        context.instance, key
                    )
                return ingest_table_cache[key]
            if upstream_id == FILE_INGEST_JOB:
                recent_fi = [
                    record
                    for record in (recent_by_job.get(FILE_INGEST_JOB) or [])
                    if _record_runs_downstream(record)
                ]
                if recent_fi:
                    matched = _latest_record_for_table(recent_fi, bronze_table or "")
                    if matched is not None:
                        return matched
                nonlocal file_ingest_window_records
                if file_ingest_window_records is None:
                    file_ingest_window_records = [
                        record
                        for record in context.instance.get_run_records(
                            filters=RunsFilter(
                                job_name=FILE_INGEST_JOB,
                                statuses=[DagsterRunStatus.SUCCESS],
                            ),
                            limit=PER_TABLE_UPSTREAM_SCAN_LIMIT,
                        )
                        if _record_runs_downstream(record)
                    ]
                return _latest_record_for_table(file_ingest_window_records, bronze_table or "")
            up_job = _upstream_job_name(upstream_id)
            recent_up = recent_by_job.get(up_job)
            if recent_up:
                return recent_up[0]
            if up_job not in upstream_latest_cache:
                recs = context.instance.get_run_records(
                    filters=RunsFilter(
                        job_name=up_job,
                        statuses=[DagsterRunStatus.SUCCESS],
                    ),
                    limit=1,
                )
                upstream_latest_cache[up_job] = recs[0] if recs else None
            return upstream_latest_cache[up_job]

        run_requests: list[RunRequest] = []
        trigger_checks: list[dict[str, Any]] = []
        skip_summaries: list[str] = []

        for pipeline in eligible:
            pipeline_id = str(pipeline["id"])
            upstream_ids = _pipeline_depends_on(pipeline)
            bronze_table, source_label = _pipeline_bronze_source(pipeline)

            # Determine whether any upstream of THIS pipeline succeeded since cursor.
            triggered_upstreams: list[str] = []
            file_ingest_other_table_only = False
            for upstream_id in upstream_ids:
                up_job = _upstream_job_name(upstream_id)
                if up_job not in recent_by_job:
                    continue
                if upstream_id == FILE_INGEST_JOB:
                    if bronze_table and bronze_table in recent_file_ingest_tables:
                        triggered_upstreams.append(upstream_id)
                    else:
                        file_ingest_other_table_only = True
                else:
                    triggered_upstreams.append(upstream_id)

            if not triggered_upstreams:
                reason = (
                    _per_table_upstream_skip(FILE_INGEST_JOB, bronze_table, source_label)
                    if file_ingest_other_table_only
                    else "No upstream SUCCESS run since last tick"
                )
                trigger_checks.append(
                    {
                        "pipelineId": pipeline_id,
                        "sensorKind": "dependency",
                        "status": "SKIPPED",
                        "checkedAt": now,
                        "runId": None,
                        "skipReason": reason,
                    }
                )
                if file_ingest_other_table_only:
                    skip_summaries.append(f"{pipeline_id}: {reason}")
                continue

            downstream_job_name = f"authored__{_dagster_safe_name(pipeline_id)}"
            # CRITICAL SECURITY INVARIANT (BLD-2 R1 BLOCKER 2): verify EVERY
            # target job name against the loaded authored jobs allowlist BEFORE
            # emitting a RunRequest.
            if downstream_job_name not in allowed_jobs:
                reason = (
                    f"target job {downstream_job_name!r} is not in the loaded "
                    "authored jobs allowlist; skipping until code-location reload"
                )
                _log_warning(
                    context,
                    f"Dependency sensor for pipeline {pipeline_id!r}: {reason}",
                )
                trigger_checks.append(
                    {
                        "pipelineId": pipeline_id,
                        "sensorKind": "dependency",
                        "status": "SKIPPED",
                        "checkedAt": now,
                        "runId": None,
                        "skipReason": reason,
                    }
                )
                skip_summaries.append(f"{pipeline_id}: {reason}")
                continue

            chain = {
                **first_entries.get(pipeline_id, {}),
                **chain_graph.get(pipeline_id, {}),
            }

            def _chain_skip(table: str | None, _chain: dict[str, ChainEntry] = chain) -> str | None:
                entry = _chain.get(table or "")
                if entry is None:
                    return None
                if not entry.parents:
                    return "BLD-14: the re-upload chain starts this pipeline on the file load"
                parents = ", ".join(entry.parents)
                return f"BLD-14: the re-upload chain starts this pipeline after {parents}"

            latest_downstream = _latest_downstream_for(downstream_job_name)
            # F1.3 (#57): never double-launch while downstream has a queued/unstarted run.
            if latest_downstream is not None and latest_downstream.start_time is None:
                reason = (
                    f"downstream has a queued run ({latest_downstream.dagster_run.run_id}); "
                    "skip until it starts so we do not double-launch"
                )
                trigger_checks.append(
                    {
                        "pipelineId": pipeline_id,
                        "sensorKind": "dependency",
                        "status": "SKIPPED",
                        "checkedAt": now,
                        "runId": None,
                        "skipReason": reason,
                    }
                )
                skip_summaries.append(f"{pipeline_id}: {reason}")
                continue

            downstream_start = (
                latest_downstream.start_time if latest_downstream is not None else None
            )
            triggering_run_id = recent_by_job[_upstream_job_name(triggered_upstreams[0])][
                0
            ].dagster_run.run_id

            reupload_root: str | None = None
            reupload_table: str | None = None
            latest_success_ids: list[str] = []
            skip_reason: str | None = None

            for upstream_id in upstream_ids:
                latest = _latest_upstream_success(upstream_id, bronze_table)
                if latest is None or latest.end_time is None:
                    if upstream_id in _PER_TABLE_UPSTREAMS:
                        skip_reason = _per_table_upstream_skip(
                            upstream_id, bronze_table, source_label
                        )
                    else:
                        skip_reason = (
                            f"upstream {upstream_id!r} has never had a SUCCESS run; "
                            f"this upstream run ({triggering_run_id}) is not enough"
                        )
                    break

                if upstream_id == FILE_INGEST_JOB:
                    chain_reason = _chain_skip(bronze_table)
                    if chain_reason is not None:
                        skip_reason = chain_reason
                        break
                    reupload_root = latest.dagster_run.run_id
                    reupload_table = bronze_table or ""
                elif upstream_id.startswith("pl-"):
                    upstream_tags = getattr(latest.dagster_run, "tags", None) or {}
                    tagged_table = upstream_tags.get(REUPLOAD_TABLE_TAG)
                    if (
                        upstream_tags.get(REUPLOAD_ROOT_TAG)
                        and tagged_table in chain
                        and upstream_id in chain[tagged_table].parents
                    ):
                        skip_reason = (
                            _chain_skip(tagged_table)
                            or "BLD-14: the re-upload chain owns this run"
                        )
                        break

                if downstream_start is not None and latest.end_time <= downstream_start:
                    if upstream_id in _PER_TABLE_UPSTREAMS and bronze_table:
                        skip_reason = (
                            f"upstream {upstream_id!r} has no SUCCESS run that loaded "
                            f"{bronze_table!r} after the downstream's most-recent "
                            f"start ({downstream_start}); this upstream run "
                            f"({triggering_run_id}) is stale"
                        )
                    else:
                        skip_reason = (
                            f"upstream {upstream_id!r} has no SUCCESS run after the "
                            f"downstream's most-recent start ({downstream_start}); "
                            f"this upstream run ({triggering_run_id}) is stale"
                        )
                    break
                latest_success_ids.append(latest.dagster_run.run_id)

            if skip_reason is not None:
                trigger_checks.append(
                    {
                        "pipelineId": pipeline_id,
                        "sensorKind": "dependency",
                        "status": "SKIPPED",
                        "checkedAt": now,
                        "runId": None,
                        "skipReason": skip_reason,
                    }
                )
                skip_summaries.append(f"{pipeline_id}: {skip_reason}")
                continue

            joined = ",".join(sorted(latest_success_ids))
            tags: dict[str, str] = {TRIGGER_TAG: DEPENDENCY_TRIGGER_VALUE}
            if reupload_root is not None and reupload_table is not None:
                tags[REUPLOAD_ROOT_TAG] = reupload_root
                tags[REUPLOAD_TABLE_TAG] = reupload_table
            # Include `pipeline_id` in the consolidated sensor's run_key so two
            # distinct downstream pipelines sharing the same upstream run do not
            # collide in Dagster's sensor-scoped run_key deduplication.
            run_requests.append(
                RunRequest(
                    run_key=f"authored-deps:{pipeline_id}:{joined}",
                    job_name=downstream_job_name,
                    tags=tags,
                )
            )
            trigger_checks.append(
                {
                    "pipelineId": pipeline_id,
                    "sensorKind": "dependency",
                    "status": "SUCCESS",
                    "checkedAt": now,
                    "runId": None,
                    "skipReason": None,
                }
            )

        next_floor = (
            max(floor, max_observed_end)
            if recent_successes
            else max(floor, now - _DEPENDENCY_CURSOR_OVERLAP_SECONDS)
        )
        if hasattr(context, "update_cursor"):
            context.update_cursor(json.dumps({"floor": next_floor}))

        _post_trigger_checks(cfg_, trigger_checks, context)

        # Never mix RunRequest and SkipReason in one tick (Dagster raises CheckError).
        if run_requests:
            yield from run_requests
            return

        if skip_summaries:
            yield SkipReason("; ".join(skip_summaries[:5]))
            return
        yield SkipReason(
            f"No dependency runs due (checked={len(eligible)}, recent_successes={len(recent_successes)})"
        )

    return _authored_dependency_sensor


def build_authored_lag_sensor(
    jobs: list[Any],
    cfg: AuthoredPipelineConfig | None = None,
) -> Any:
    """BLD-24 D4a (`LH-BLD-1-12` & `LH-EXTRA-16`): ONE consolidated `Dagster`
    target-lag sensor shared by every authored pipeline.

    Replaces per-pipeline `authored__<id>_lag` sensors so sensor daemon work
    stays `O(1)` regardless of fleet size.

    - `minimum_interval_seconds=30`: matches `pipeline_lag::CHECK_INTERVAL_SECONDS`
      so every active lag pipeline is checked within the 90 s staleness window
      (`BLD-2-AC5`).
    - `default_status=DefaultSensorStatus.RUNNING`: the single shared sensor
      must run automatically at startup without manual toggling; pausing or
      resuming individual pipelines is handled live in SQL by
      `POST /api/pipelines/runnable/lag-checks` (`status = 'ready'`).
    - Security invariant (`BLD-2` R1 BLOCKER 2): builds an explicit allowlist
      `{job.name: job}` from the loaded authored jobs and verifies EVERY
      `jobName` returned by the API against that allowlist before emitting a
      `RunRequest` — never launches arbitrary job names.
    - Never mixes `RunRequest` and `SkipReason` in one tick (`Dagster` raises
      `CheckError` if both are yielded): yields ONLY `RunRequest`s when one or
      more launches are due, or ONE `SkipReason` when zero runs are due.
    """
    allowed_jobs: dict[str, Any] = {}
    for job_def in jobs:
        job_name = getattr(job_def, "name", None)
        if isinstance(job_name, str) and job_name and job_name not in allowed_jobs:
            allowed_jobs[job_name] = job_def

    @sensor(
        name=AUTHORED_LAG_SENSOR_NAME,
        jobs=list(allowed_jobs.values()),
        minimum_interval_seconds=30,
        default_status=DefaultSensorStatus.RUNNING,
    )
    def _authored_lag_sensor(context: Any) -> Any:
        cfg_ = cfg or AuthoredPipelineConfig.from_env()
        if not cfg_.run_token:
            # BLD-2 review R2 SHOULD-FIX 12: log once why no checks happen when run token unset.
            cursor = getattr(context, "cursor", None)
            if cursor != "token_unset_warned":
                context.log.warning(
                    "Target lag batch check: DISPAR_RUN_TOKEN is unset; no lag checks will run"
                )
                if hasattr(context, "update_cursor"):
                    context.update_cursor("token_unset_warned")
            yield SkipReason("DISPAR_RUN_TOKEN is unset; skipping target-lag batch check")
            return

        url = f"{cfg_.api_url}/api/pipelines/runnable/lag-checks"
        try:
            resp = requests.post(
                url,
                headers=_headers(cfg_),
                timeout=LAG_BATCH_TIMEOUT_SECONDS,
            )
            if module_gate.response_is_module_disabled(resp):
                raise module_gate.ModuleDisabledError(
                    "pipelines", "/api/pipelines/runnable/lag-checks"
                )
            resp.raise_for_status()
        except module_gate.ModuleDisabledError as exc:
            module_gate.log_module_disabled_once(
                exc.feature, exc.path, getattr(context, "log", None)
            )
            yield SkipReason("pipelines is switched off on this installation; skipping tick")
            return
        except requests.RequestException as exc:
            # Transport, timeout, 4xx, or 5xx: skip this tick cleanly and retry next interval.
            context.log.warning(
                f"Target lag batch check failed ({exc}); skipping tick"
            )
            yield SkipReason("Target lag batch check unavailable; skipping tick")
            return

        try:
            body = resp.json()
        except ValueError as exc:
            context.log.warning(
                f"Target lag batch check returned non-JSON response ({exc}); skipping tick"
            )
            yield SkipReason("Target lag batch check returned invalid JSON; skipping tick")
            return

        if not isinstance(body, dict):
            context.log.warning(
                "Target lag batch check returned non-object JSON payload; skipping tick"
            )
            yield SkipReason("Target lag batch check returned invalid payload; skipping tick")
            return

        decisions = body.get("decisions")
        if decisions is None:
            decisions = []
        if not isinstance(decisions, list):
            context.log.warning(
                "Target lag batch check returned non-list decisions; skipping tick"
            )
            yield SkipReason("Target lag batch check returned invalid decisions; skipping tick")
            return

        run_requests: list[RunRequest] = []
        for item in decisions:
            if not isinstance(item, dict) or item.get("decision") != "run":
                continue
            pipeline_id = item.get("pipelineId")
            run_key = item.get("runKey")
            target_job_name = item.get("jobName")
            if not isinstance(run_key, str) or not run_key:
                context.log.warning(
                    f"Target lag batch check for pipeline {pipeline_id!r} returned decision 'run' "
                    "without runKey; skipping item"
                )
                continue
            # CRITICAL SECURITY INVARIANT (BLD-2 R1 BLOCKER 2): verify EVERY
            # returned jobName against the loaded authored jobs allowlist
            # BEFORE emitting a RunRequest.
            if not isinstance(target_job_name, str) or target_job_name not in allowed_jobs:
                context.log.warning(
                    f"Target lag batch check for pipeline {pipeline_id!r} returned unexpected "
                    f"jobName {target_job_name!r} (allowed: {sorted(allowed_jobs)}); skipping item"
                )
                continue

            raw_tags = item.get("tags")
            tags: dict[str, str] = {}
            if isinstance(raw_tags, dict):
                for key, value in raw_tags.items():
                    if isinstance(key, str) and value is not None:
                        tags[key] = str(value)
            # Always stamp `lakehouse/trigger = "lag"` so API run trigger
            # labelling identifies lag-triggered runs even under the single
            # consolidated `authored_lag_sensor`.
            tags[LAG_TRIGGER_TAG] = LAG_TRIGGER_VALUE
            run_requests.append(
                RunRequest(
                    run_key=run_key,
                    job_name=target_job_name,
                    tags=tags,
                )
            )

        # Never mix RunRequest and SkipReason in one tick (Dagster raises CheckError).
        if run_requests:
            yield from run_requests
            return

        checked = body.get("checked", 0)
        waiting = body.get("waiting", 0)
        yield SkipReason(f"No lag runs due (checked={checked}, waiting={waiting})")

    return _authored_lag_sensor


def _canonical_table_location(location: str) -> str:
    """Canonicalize `<zone>.<table>` so legacy `gold` and `serving` match
    each other everywhere pipeline graphs join outputs to inputs (BLD-19)."""
    if "." not in location:
        return location
    zone, table = location.split(".", 1)
    return f"{_canonical_clickhouse_zone(zone)}.{table}"


def _pipeline_target(p: dict[str, Any]) -> str:
    if p.get("target"):
        return _canonical_table_location(str(p["target"]))
    defn = p.get("definition") or {}
    zone = defn.get("targetZone") or p.get("targetZone") or p.get("target_zone") or ""
    table = defn.get("targetTable") or p.get("targetTable") or p.get("target_table") or ""
    if zone and table:
        return f"{_canonical_clickhouse_zone(str(zone))}.{table}"
    return ""


def _pipeline_outputs(p: dict[str, Any]) -> list[str]:
    """Every table a pipeline writes (BLD-17 P8): its declared target, then
    each step it publishes as a table of its own.

    Accepts both full `RunnablePipeline` dicts (`definition.published`) and
    slim `GET /api/pipelines/runnable/triggers` rows (top-level `published`).
    Zones are canonicalised (`gold` is served as `serving`) the way every other
    table name in this module is, and a published entry the payload does not
    describe as `{zone, table}` is skipped rather than guessed at.
    """
    outputs = [_pipeline_target(p)]
    defn = p.get("definition") or {}
    published = defn.get("published") if isinstance(defn.get("published"), list) else p.get("published")
    if isinstance(published, list):
        for entry in published:
            if not isinstance(entry, dict):
                continue
            zone = entry.get("zone")
            table = entry.get("table")
            if isinstance(zone, str) and zone and isinstance(table, str) and table:
                outputs.append(f"{_canonical_clickhouse_zone(zone)}.{table}")
    return [output for output in outputs if output]


def _pipeline_sources(p: dict[str, Any]) -> list[str]:
    """Every table a pipeline reads (BLD-1 part 1 / D11, review R1-B7).

    Accepts both full `RunnablePipeline` dicts (`definition.inputs`) and slim
    `GET /api/pipelines/runnable/triggers` rows (top-level `inputs`), falling
    back to `source` and `sourceZone`/`sourceTable` — the same fallback the
    store's own `input_tables_of` makes.
    """
    defn = p.get("definition") or {}
    raw_inputs = defn.get("inputs") if isinstance(defn.get("inputs"), list) and defn.get("inputs") else p.get("inputs")
    tables = [
        f"{_canonical_clickhouse_zone(str(i.get('zone')))}.{i.get('table')}"
        for i in (raw_inputs or [])
        if isinstance(i, dict) and i.get("zone") and i.get("table")
    ]
    if tables:
        return tables
    if p.get("source"):
        return [_canonical_table_location(str(p["source"]))]
    zone = defn.get("sourceZone") or p.get("sourceZone") or p.get("source_zone") or ""
    table = defn.get("sourceTable") or p.get("sourceTable") or p.get("source_table") or ""
    if zone and table:
        return [f"{_canonical_clickhouse_zone(str(zone))}.{table}"]
    return []


def _pipeline_tenant(p: dict[str, Any]) -> str | None:
    t = p.get("tenantId") or p.get("tenant_id")
    return str(t) if t is not None else None


def _pipeline_depends_on(p: dict[str, Any]) -> list[str]:
    deps = p.get("dependsOn") or p.get("depends_on") or []
    return [str(d) for d in deps]


# ── BLD-14: the re-upload chain graph ──────────────────────────────────────
#
# `DEC-22` says a re-upload runs the pipelines DOWNSTREAM of the ones that
# read the loaded table, not just those. The order already exists as data:
# `_pipeline_target(A)` in `_pipeline_sources(B)` (BLD-1 part 1 D11, the same
# rule as the store's `input_tables_of`). This pure module derives nothing
# new from the wire: it reuses those two helpers and applies D3's rule.
REUPLOAD_ROOT_TAG = "lakehouse/reupload-root"
REUPLOAD_TABLE_TAG = "lakehouse/reupload-table"
# P5: waiting for a chain's parents ends at the authored run limit.
CHAIN_WAIT_LIMIT_SECONDS = DEFAULT_RUN_LIMIT_SECONDS


@dataclass(frozen=True)
class ChainEntry:
    """One pipeline's place in one bronze table's re-upload chain.

    `parents` are the direct predecessors inside the chain; `ancestors` are
    every node that can reach it, so a failure two steps up can be named as
    the cause (D9). Both are sorted tuples so two callers that derive the
    graph from different payload orders agree byte for byte.
    """

    parents: tuple[str, ...]
    ancestors: tuple[str, ...]


def _chain_cyclic_nodes(edges: dict[str, set[str]]) -> set[str]:
    """Every node on a directed cycle (Tarjan's SCC), or nothing.

    P2 leaves a cycle out rather than refusing to save such pipelines: a
    node that waits on itself would never launch. An edge out of a cycle is
    also gone once the cycle's nodes are dropped, so anything reachable
    only through the loop is left out with it.
    """
    index = 0
    indices: dict[str, int] = {}
    low: dict[str, int] = {}
    stack: list[str] = []
    on_stack: set[str] = set()
    cyclic: set[str] = set()

    def visit(node: str) -> None:
        nonlocal index
        indices[node] = low[node] = index
        index += 1
        stack.append(node)
        on_stack.add(node)
        for nxt in edges[node]:
            if nxt not in indices:
                visit(nxt)
                low[node] = min(low[node], low[nxt])
            elif nxt in on_stack:
                low[node] = min(low[node], indices[nxt])
        if low[node] == indices[node]:
            component: list[str] = []
            while True:
                member = stack.pop()
                on_stack.discard(member)
                component.append(member)
                if member == node:
                    break
            if len(component) > 1:
                cyclic.update(component)

    for node in edges:
        if node not in indices:
            visit(node)
    return cyclic


def _reupload_starter_table(pipeline: dict[str, Any]) -> str | None:
    """Bronze table name if `pipeline` starts a re-upload chain (BLD-14 D4),
    or `None`.

    A chain starter is a `ready` pipeline with NO `targetLag` (BLD-2 D3:
    setting a target lag on the Bronze-reading pipeline itself replaces its
    `file_ingest_job` trigger so `BLD-2-AC1`/`AC3` still hold),
    `file_ingest_job` in `dependsOn`, and a first input in `bronze`.
    Accepts both full `RunnablePipeline` dicts and slim trigger rows.
    """
    if pipeline.get("targetLag") is not None:
        return None
    if FILE_INGEST_JOB not in _pipeline_depends_on(pipeline):
        return None
    definition = pipeline.get("definition") or {}
    source_zone = definition.get("sourceZone") or pipeline.get("sourceZone")
    source_table = definition.get("sourceTable") or pipeline.get("sourceTable")
    if source_zone == "bronze" and source_table:
        return str(source_table)
    inputs = definition.get("inputs") if isinstance(definition.get("inputs"), list) and definition.get("inputs") else pipeline.get("inputs")
    if isinstance(inputs, list) and inputs:
        first_input = inputs[0]
        if (
            isinstance(first_input, dict)
            and first_input.get("zone") == "bronze"
            and first_input.get("table")
        ):
            return str(first_input["table"])
    return None


def _reupload_chain_nodes_edges(
    pipelines: list[dict[str, Any]],
) -> tuple[dict[str, dict[str, Any]], dict[str, set[str]], dict[str, set[str]]]:
    """Ready tenanted nodes and D3 edges, with P2's cycles removed. Shared by
    the downstream graph and by the first-pipeline entry map (BLD-14 review R2)
    so the two launchers derive the same order from one set of helpers.

    BLD-26 (`LH-BLD-15-07`): downstream pipelines with `targetLag` stay in
    the node set so an explicit Bronze re-upload cascades deterministically
    Bronze -> Silver -> Gold in order, stops on Silver failure, and populates
    `GET /api/pipelines/{id}/reupload-chain`, while `targetLag` on a first
    (Bronze-reading) pipeline still keeps it out of chain starters (see
    [`_reupload_starter_table`], preserving BLD-2 D3 / AC1 / AC3).
    """
    nodes: dict[str, dict[str, Any]] = {}
    tenants: dict[str, str] = {}
    for pipeline in pipelines:
        pipeline_id = pipeline.get("id")
        if not isinstance(pipeline_id, str) or not pipeline_id:
            continue
        tenant = _pipeline_tenant(pipeline)
        if pipeline.get("status") != "ready" or tenant is None:
            continue
        nodes[pipeline_id] = pipeline
        tenants[pipeline_id] = tenant

    # Index `(tenant, output_table) -> list[upstream_id]` so edge construction
    # runs in O(N + E) instead of O(N^2) at 1,000+ pipelines (`BLD-24` D4b).
    producers_by_key: dict[tuple[str, str], list[str]] = {}
    for upstream_id, upstream in nodes.items():
        # BLD-17 P8: a downstream pipeline reading any table this one writes —
        # its output or a published step — is downstream of it.
        tenant = tenants[upstream_id]
        for output in _pipeline_outputs(upstream):
            producers_by_key.setdefault((tenant, output), []).append(upstream_id)

    successors: dict[str, set[str]] = {pid: set() for pid in nodes}
    predecessors: dict[str, set[str]] = {pid: set() for pid in nodes}
    for downstream_id, downstream in nodes.items():
        tenant = tenants[downstream_id]
        for source in _pipeline_sources(downstream):
            for upstream_id in producers_by_key.get((tenant, source), ()):
                if upstream_id == downstream_id:
                    continue
                successors[upstream_id].add(downstream_id)
                predecessors[downstream_id].add(upstream_id)

    cyclic = _chain_cyclic_nodes(successors)
    for node in cyclic:
        nodes.pop(node, None)
        successors.pop(node, None)
        predecessors.pop(node, None)
    for node in successors:
        successors[node] -= cyclic
        predecessors[node] -= cyclic
    return nodes, successors, predecessors


def reupload_first_pipeline_entries(
    pipelines: list[dict[str, Any]],
) -> dict[str, dict[str, ChainEntry]]:
    """The first pipelines a re-upload reaches, each with an empty chain
    entry (BLD-14 review R2 BLOCKER, option A). The chain sensor owns THEIR
    launch too -- same `run_key` per re-upload and pipeline -- so a newer
    load that ends while an older first run is queued still gets its own
    tagged run; `authored_dependency_sensor` steps aside for the file load
    instead. Uses the same P1/P2/D4 helpers as `reupload_chain_graph`, never a
    second order.
    """
    nodes, _successors, _predecessors = _reupload_chain_nodes_edges(pipelines)
    entries: dict[str, dict[str, ChainEntry]] = {}
    for pipeline_id, pipeline in nodes.items():
        table = _reupload_starter_table(pipeline)
        if not table:
            continue
        entries.setdefault(pipeline_id, {})[table] = ChainEntry(
            parents=(), ancestors=()
        )
    return entries


def reupload_chain_graph(
    pipelines: list[dict[str, Any]],
) -> dict[str, dict[str, ChainEntry]]:
    """Derive, per pipeline id and bronze table, its chain place (D3, P1-P2,
    amended by BLD-26 for downstream target-lag pipelines).

    A node is a `ready` pipeline with a tenant. An edge A -> B is D3's rule:
    same tenant, A != B and A's target (or published table) is one of B's
    inputs. Nodes on a cycle are dropped (P2). A chain starts at a pipeline
    with no target lag whose first input is `bronze.<T>` with `file_ingest_job`
    in `dependsOn` (D4) and reaches every ready pipeline downstream of it —
    including downstream pipelines with `targetLag` so re-uploads cascade
    Bronze -> Silver -> Gold and record chain steps (`LH-BLD-15-07`); a
    reached pipeline with no parent in that reach has no entry (the switch
    being off on the first pipeline leaves nothing below it in the chain).
    """
    nodes, successors, predecessors = _reupload_chain_nodes_edges(pipelines)

    first_by_table: dict[str, set[str]] = {}
    for pipeline_id, pipeline in nodes.items():
        table = _reupload_starter_table(pipeline)
        if not table:
            continue
        first_by_table.setdefault(table, set()).add(pipeline_id)

    graph: dict[str, dict[str, ChainEntry]] = {}
    for table, first_pipelines in first_by_table.items():
        reach: set[str] = set()
        pending = list(first_pipelines)
        while pending:
            current = pending.pop()
            if current in reach:
                continue
            reach.add(current)
            pending.extend(successors.get(current, set()) - reach)
        for pipeline_id in reach:
            parents = tuple(sorted(predecessors[pipeline_id] & reach))
            if not parents:
                continue
            ancestors: set[str] = set()
            pending = list(parents)
            while pending:
                current = pending.pop()
                if current in ancestors:
                    continue
                ancestors.add(current)
                pending.extend(predecessors.get(current, set()) & reach)
            entry = ChainEntry(parents=parents, ancestors=tuple(sorted(ancestors)))
            graph.setdefault(pipeline_id, {})[table] = entry
    return graph


# Built at Dagster code-load time, same pattern `agent_run_schedules`
# (`agent_runs.py`) uses -- see `_fetch_authored_pipelines`'s doc comment
# for every way this degrades to empty lists without raising.
#
# Plain assignments rather than tuple unpacking, so
# `ops/lint/check_intra_package_imports.py` (which reads module-level
# names statically) sees every name `definitions.py` imports.
_authored_jobs_and_schedules_and_deps = build_authored_definitions()
authored_jobs = _authored_jobs_and_schedules_and_deps[0]
authored_schedules = _authored_jobs_and_schedules_and_deps[1]
_authored_pipeline_jobs = _authored_jobs_and_schedules_and_deps[2]
authored_dependency_sensor = build_authored_dependency_sensor(authored_jobs)
authored_lag_sensor = build_authored_lag_sensor(authored_jobs)
