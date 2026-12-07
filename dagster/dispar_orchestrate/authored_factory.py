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
* an `authored__<id>_after` run_status_sensor when the pipeline's
  `dependsOn` is non-empty AND its `status` is `ready` (R3 plan 2a, F1.2).
  The sensor fires after a SUCCESS run of any of its upstreams; it yields
  a `RunRequest` only when EVERY upstream has had a SUCCESS run that
  finished AFTER this pipeline's most-recent start time (ALL semantics —
  see `build_authored_dependency_sensor` for the rule, named
  upstream-by-upstream in the `SkipReason` so the UI can show "waiting on
  <id>"). A `paused` pipeline contributes NO sensor: the orchestrator
  keeps the sensor's RUNNING/STOPPED state across a code-location
  reload, so the `paused` branch has to skip the sensor AND the API
  `authored_status` route has to stop the stored sensor next to the
  schedule (F1.2);
* an `authored__<id>_lag` sensor when the pipeline has a time-based target lag
  (`targetLag.kind == 'lag'`) AND its status is `ready` (BLD-2 D3/D6). A target lag
  replaces both the cron schedule and the dependency `_after` sensor while set (D3).
  The sensor evaluates `POST /api/pipelines/runnable/{id}/lag-check` every 30 seconds
  (`minimum_interval_seconds=30`), balancing responsive freshness for pipelines with short
  targets (down to 1 minute; BLD-2 review R3 BLOCKER 3) against the database cost of querying input snapshot tokens
  and ClickHouse content fingerprints across authored pipelines (D6).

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
    JobSelector,
    RetryPolicy,
    RunRequest,
    RunsFilter,
    ScheduleDefinition,
    SkipReason,
    job,
    op,
    run_status_sensor,
    sensor,
)

from dispar_orchestrate import op_metadata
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

    `requests.RequestException` propagates UNWRAPPED, and the op retries: an
    unreachable API, a timeout or a 5xx are the infrastructure failures the
    retry policy exists for.
    """
    resp = requests.post(
        f"{cfg.api_url}/api/pipelines/runnable/{quote(pipeline_id, safe='')}/compile",
        headers=_headers(cfg),
        timeout=60,
    )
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
    resp = requests.post(
        f"{cfg.api_url}/api/pipelines/runnable/{quote(pipeline_id, safe='')}/publish-check",
        headers=_headers(cfg),
        json=body,
        timeout=60,
    )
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


def build_authored_dependency_sensors(
    pipeline_jobs: list[tuple[dict[str, Any], Any]],
) -> list[Any]:
    """R3 plan 2a: one `run_status_sensor` per authored pipeline with
    non-empty `depends_on`. Built from the `(pipeline, job)` list
    `build_authored_definitions` returned so each sensor's
    `request_job` is the SAME `JobDefinition` instance the code
    location's `jobs=` list holds (see `build_authored_definitions`'s
    docstring for the F1.1 BLOCKER this avoids). `run_jobs` does the
    HTTP fetch itself, so this function takes a plain list and is
    unit-testable without monkeypatching `requests`."""
    # BLD-14 D7: one chain per re-upload owns a pipeline's run when the
    # graph gives it chain parents, so the `_after` sensor must not also
    # launch it. Both sensors are built from the SAME payload list, so
    # they derive the same D3 order rather than two copies of the rule.
    payloads = [p for p, _ in pipeline_jobs]
    chain_graph = reupload_chain_graph(payloads)
    # BLD-14 review R2: the chain also owns a first pipeline's launch, so
    # `_after` must step aside for its file load too. The graph has no entry
    # for a first pipeline without parents; add the empty one from D4. A
    # pipeline that is both first and downstream keeps its graph entry.
    first_entries = reupload_first_pipeline_entries(payloads)
    sensors: list[Any] = []
    for pipeline, authored_job in pipeline_jobs:
        pipeline_id = str(pipeline.get("id"))
        chain = {**first_entries.get(pipeline_id, {}), **chain_graph.get(pipeline_id, {})}
        sensor = build_authored_dependency_sensor(
            pipeline,
            authored_job,
            chain=chain,
        )
        if sensor is not None:
            sensors.append(sensor)
    return sensors


def build_authored_jobs(cfg: AuthoredPipelineConfig | None = None) -> list[Any]:
    return build_authored_definitions(cfg)[0]


# R3 plan 2a: a run_status_sensor per authored pipeline with non-empty
# `depends_on`. Named `authored__<safe_id>_after` so the `job_name`/
# `schedule_name` sanitize rule (`_dagster_safe_name`) matches what the
# Rust API layer produces (see `routes::authored_pipelines::sensor_name`
# in `lakehouse-api`, used by `GET /api/pipelines/{id}/schedule-ticks`
# when fetching this sensor's ticks).
#
# Default status RUNNING — a sensor that ships STOPPED silently never
# fires; if the author did not want chains to trigger they would have
# left `depends_on` empty (and this function would not have been called
# for this row). DAGSTER_REPO and DAGSTER_LOCATION match
# `DgClient::with_repository`'s defaults so the selector targets the
# same code location the API's launches go to.
DAGSTER_REPO = "__repository__"
DAGSTER_LOCATION = "dispar_orchestrate.definitions"


def _upstream_job_selector(upstream_id: str) -> JobSelector:
    """Map an upstream id to a `JobSelector` for the `monitored_jobs`
    list. Authored ids become the safe job name the factory gave them
    (`authored__<safe_id>`); Dagster-native ids are used verbatim. R3
    plan 2a."""
    job_name = f"authored__{_dagster_safe_name(upstream_id)}" if upstream_id.startswith("pl-") else upstream_id
    return JobSelector(
        location_name=DAGSTER_LOCATION,
        repository_name=DAGSTER_REPO,
        job_name=job_name,
    )


# ── BLD-4 / D1 + DATA-19 / D1: a load triggers only the pipelines it fed ──

# Where a load's run config says which table it wrote:
# `ops.ingest_uploaded_file.config.bronze_table_name`, exactly the shape
# `routes::uploads::run_config` launches `file_ingest_job` with. The op
# NAME is the key, not the job name, so a rename of the job would not
# silently change the filter into a match-nothing one.
FILE_INGEST_OP_CONFIG = ("ops", "ingest_uploaded_file", "config", "bronze_table_name")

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


def build_authored_dependency_sensor(
    pipeline: dict[str, Any], authored_job: Any, chain: dict[str, ChainEntry] | None = None
) -> Any | None:
    """One `run_status_sensor` for `pipeline`, or `None` when it has no
    `dependsOn`. Reads `dependsOn` (camelCase), matching the wire
    format the Rust `RunnablePipeline` serializes under
    `#[serde(rename_all = "camelCase")]` — R3 plan 2a wire-format fix.
    A `paused` pipeline gets no sensor at all (F1.2, #57): the
    orchestrator keeps a vanished sensor's RUNNING state across a
    reload, so a paused chain has to be stopped rather than rebuilt.

    The sensor watches every upstream's SUCCESS run. On each firing
    tick it requires ALL upstreams to have a SUCCESS run that ended
    after the downstream's most-recent run started -- or simply a
    SUCCESS run when the downstream has never run (R3 plan 2a ALL
    semantics). The downstream's latest run is the freshness anchor;
    while that run has no `start_time` (queued / not started /
    started-but-empty) the sensor skips, so a queued launch is never
    double-fired. When an upstream is behind, the sensor yields a
    `SkipReason` naming it, stopping the walk at the first one to keep
    the per-tick work bounded by the number of upstreams.

    When every upstream is fresh, the sensor yields ONE
    `RunRequest(run_key=f"authored-deps:{sorted latest upstream SUCCESS
    run ids}")` per round of upstream successes, not one per upstream.
    Two upstreams that succeed in the same tick ask for the same
    sorted key, so Dagster's own dedup drops the second and the
    downstream launches once (R3 plan 2a).

    `monitored_jobs` accepts `JobSelector`s (for cross-location
    upstreams like `ingest_job`); `request_job` must be the
    `JobDefinition` this code location built -- Dagster 1.13.20's
    `SensorDefinition.__init__` coerces `request_job` through
    `AutomationTarget.from_coercible`, which only handles
    `JobDefinition`/`UnresolvedAssetJobDefinition` (not selectors).
    Verified against dagster 1.13.20's `run_status_sensor` signature.

    TWO upstreams are per-table, so the freshness walk filters them
    (`DATA-19` / D1 and `BLD-4` / D1): a pipeline counts only the SUCCESS
    runs that loaded ITS source table, and a load of any other table never
    triggers it. `file_ingest_job` writes ONE table per run and reads it from
    the run's config; `ingest_job` writes EVERY selected object of ONE
    connector per run and reads it from the materialization that run logged
    (`_latest_record_for_ingest_table`). Everything else keeps the
    unfiltered rule above, byte for byte.

    BLD-14 D5/D7: `chain` is this pipeline's D3 entry map (`table` ->
    [`ChainEntry`]). When a file load of a table it belongs to is the fresh
    upstream, the chain sensor owns that launch and this sensor skips; a
    run of a chain parent tagged with the same re-upload root skips too.
    Otherwise a file load's `RunRequest` carries the two re-upload tags so
    the downstream chain can tell which load it came from. A manual or
    scheduled upstream still triggers this sensor exactly as before.
    """
    # BLD-2 D3: A target lag (either kind) replaces the dependency (_after) sensor while it is set.
    # The dependsOn list stays stored, so clearing the target lag restores the chain sensor (AC8).
    if pipeline.get("targetLag") is not None:
        return None
    depends_on = pipeline.get("dependsOn") or []
    if not depends_on:
        return None
    # F1.2 SHOULD-FIX (#57): a paused pipeline must NOT get a chain sensor.
    # The orchestrator keeps the sensor's RUNNING/STOPPED state across a
    # reload (Dagster keys instigator state by a name-based `selector_id`
    # in `sql_schedule_storage.py:110-128`, and the daemon never stops
    # states that disappeared from code). Pausing a chained pipeline
    # therefore meant a sensor shipped RUNNING continued to fire; the
    # `routes::pipelines::authored_status` toggle stops the sensor at
    # pause time so the chain truly goes quiet (the same toggle that
    # stops the schedule). A `ready` pipeline re-enters `default_status
    # =RUNNING` after a reload; the API path that flips `paused` ->
    # `ready` also re-starts the sensor in the same toggle.
    if pipeline.get("status") == "paused":
        return None
    monitored = [_upstream_job_selector(dep) for dep in depends_on]
    downstream_safe = _dagster_safe_name(pipeline["id"])
    upstream_ids = list(depends_on)
    # BLD-4 / D1 + DATA-19 / D1: the Bronze table whose load may trigger
    # THIS pipeline, and `None` for every other shape. A `file_ingest_job` or
    # `ingest_job` upstream only ever means "run me again when this table is
    # loaded", and only a `bronze` source names such a table -- the zone a
    # load writes (`routes::uploads::run_config`,
    # `ingest_factory.py`'s `bronze.<target>` materialization). A pipeline
    # whose source is `silver`/`serving` (Gold)/... has no Bronze table to match, so
    # its filtered upstream matches nothing and the chain waits with a
    # reason rather than firing on every load. The API refuses that
    # combination on create/update/restore
    # (`routes::authored_pipelines`'s per-table upstream validator, the
    # `DATA-19` one `file_ingest_job` introduced); this is the same rule
    # applied to a stored row that predates it.
    definition = pipeline.get("definition") or {}
    source_zone = definition.get("sourceZone")
    source_table = definition.get("sourceTable")
    bronze_table = source_table if source_zone == "bronze" else None
    source_label = (
        f"{source_zone}.{source_table}"
        if source_zone and source_table
        else "a source that names no bronze table"
    )
    chain = chain or {}

    def _chain_skip(table: str | None) -> str | None:
        entry = chain.get(table or "")
        if entry is None:
            return None
        parents = ", ".join(entry.parents)
        return f"BLD-14: the re-upload chain starts this pipeline after {parents}"

    @run_status_sensor(
        run_status=DagsterRunStatus.SUCCESS,
        name=f"authored__{downstream_safe}_after",
        monitored_jobs=monitored,
        request_job=authored_job,
        default_status=DefaultSensorStatus.RUNNING,
        description=(
            f"Triggers pipeline {pipeline['id']!r} when every upstream in "
            f"{upstream_ids!r} has had a SUCCESS run after this pipeline's "
            "most-recent start (R3 plan 2a)."
        ),
    )
    def _dependency_sensor(context: Any) -> Any:
        # D5: a fresh file load gives the RunRequest its two tags; a manual
        # or scheduled upstream leaves them unset. Both are per-tick state.
        reupload_root: str | None = None
        reupload_table: str | None = None
        # `context.dagster_run` is the upstream run that triggered THIS
        # tick -- it is always SUCCESS here (`run_status=SUCCESS` on the
        # decorator).
        upstream_run = context.dagster_run
        # The downstream's most-recent run, regardless of outcome:
        # what we need to beat is "started after this point in time".
        # F1.3 (#57): a downstream with no `start_time` (its latest run
        # is QUEUED / NOT_STARTED / STARTED-but-empty) is NOT the same
        # as "no run yet" -- the queued run is the chain's previous
        # launch and we MUST wait for it before re-firing. The walk
        # below checks every upstream against either the downstream's
        # `start_time` (when it has one) or its `creation_time` (when
        # the latest run has not started yet) -- never "no comparison
        # point", which was the buggy "first-success fires the chain"
        # behaviour the old code shipped.
        # Why RECORDS and not runs (`DATA-19` gate finding): in Dagster
        # 1.13.20 a run's times live on the storage record
        # (`RunRecord.start_time` / `.end_time`), NOT on the `DagsterRun`
        # that `instance.get_runs` returns -- `DagsterRun.__new__` takes
        # no `start_time` at all. Reading it off the run raised
        # `AttributeError: 'DagsterRun' object has no attribute
        # 'start_time'` on EVERY tick of a real chain, so the chain never
        # fired; `ops/g9`'s step 10 is what caught it, from the sensor
        # tick's own FAILURE. `R3 plan 2a`'s unit tests could not: their
        # stub defined the attributes the storage no longer puts there.
        downstream_records = context.instance.get_run_records(
            filters=RunsFilter(job_name=f"authored__{downstream_safe}"),
            limit=1,
        )
        latest_downstream = downstream_records[0] if downstream_records else None
        # F1.3 (#57): "downstream has a queued run" is the
        # `latest_downstream is not None and latest_downstream.start_time
        # is None` branch -- the chain's previous launch is still in
        # flight, so we MUST NOT yield a fresh RunRequest until the
        # queued run actually starts (and beats its upstream checks).
        if latest_downstream is not None and latest_downstream.start_time is None:
            yield SkipReason(
                f"downstream has a queued run ({latest_downstream.dagster_run.run_id}); "
                "skip until it starts so we do not double-launch"
            )
            return
        # The freshness anchor: every upstream must have a SUCCESS run
        # that finished AFTER this point. `start_time` when the
        # downstream has run; `None` when it has never run (the
        # "first-ever" case where the old code already let the chain
        # fire without waiting -- we keep that branch but ALSO require
        # EVERY upstream to have had a SUCCESS, see below).
        downstream_start = (
            latest_downstream.start_time if latest_downstream is not None else None
        )
        # F1.3 (#57): every upstream must have a SUCCESS run, not
        # "any one upstream has a SUCCESS run". Walking every upstream
        # in `upstream_ids` and asking `instance.get_runs` with a
        # SUCCESS filter is what catches the "one upstream never
        # succeeded, but the others have" case the old code missed --
        # yielding a SkipReason that names the upstream that is still
        # behind. The first stale upstream encountered is the one we
        # name in the skip reason; the walk stops there to keep the
        # per-tick work bounded by the number of upstreams.
        #
        # `run_key` is derived from the SORTED set of the upstreams'
        # latest SUCCESS run ids, so one round of upstream successes
        # requests exactly ONE downstream run, not one per upstream:
        # two upstreams that succeed in the same tick (each firing
        # its own sensor tick) ask the daemon for the same
        # `run_key`, and the daemon's own dedup drops the second.
        latest_success_ids: list[str] = []
        for upstream_id in upstream_ids:
            upstream_job_name = (
                f"authored__{_dagster_safe_name(upstream_id)}"
                if upstream_id.startswith("pl-")
                else upstream_id
            )
            # DATA-19 / D1 + BLD-4 / D1: two upstreams are per-TABLE, so
            # their newest run is not enough -- the newest run THAT LOADED
            # THIS PIPELINE'S TABLE is. `file_ingest_job` is one table per
            # run and reads it from the run config; `ingest_job` is one
            # connector per run and reads it from the run's own
            # materialization. Everything else asks for one run exactly as
            # before.
            if upstream_id == INGEST_JOB:
                latest = _latest_record_for_ingest_table(
                    context.instance, bronze_table or ""
                )
            else:
                filtered = upstream_id == FILE_INGEST_JOB
                upstream_records = context.instance.get_run_records(
                    filters=RunsFilter(
                        job_name=upstream_job_name,
                        statuses=[DagsterRunStatus.SUCCESS],
                    ),
                    limit=PER_TABLE_UPSTREAM_SCAN_LIMIT if filtered else 1,
                )
                latest = (
                    _latest_record_for_table(upstream_records, bronze_table or "")
                    if filtered
                    else (upstream_records[0] if upstream_records else None)
                )
            if latest is None or latest.end_time is None:
                if upstream_id in _PER_TABLE_UPSTREAMS:
                    yield SkipReason(
                        _per_table_upstream_skip(upstream_id, bronze_table, source_label)
                    )
                    return
                yield SkipReason(
                    f"upstream {upstream_id!r} has never had a SUCCESS run; "
                    f"this upstream run ({upstream_run.run_id}) is not enough"
                )
                return
            # BLD-14 D5/D7: a fresh file load of a table this pipeline is
            # in the chain for belongs to the chain sensor, not to this
            # one. Remember the root so an untagged chain (P10's floor)
            # still passes the re-upload tags to its RunRequest.
            if upstream_id == FILE_INGEST_JOB and latest is not None and latest.end_time is not None:
                if (reason := _chain_skip(bronze_table)) is not None:
                    yield SkipReason(reason)
                    return
                reupload_root = latest.dagster_run.run_id
                reupload_table = bronze_table or ""
            elif (
                upstream_id.startswith("pl-")
                and latest is not None
                and latest.end_time is not None
            ):
                # An upstream pipeline's run tagged by the chain sensor is
                # also owned by that chain: this sensor must not launch a
                # second run for the same re-upload (D7).
                upstream_tags = getattr(latest.dagster_run, "tags", None) or {}
                tagged_table = upstream_tags.get(REUPLOAD_TABLE_TAG)
                if (
                    upstream_tags.get(REUPLOAD_ROOT_TAG)
                    and tagged_table in chain
                    and upstream_id in chain[tagged_table].parents
                ):
                    yield SkipReason(
                        _chain_skip(tagged_table) or "BLD-14: the re-upload chain owns this run"
                    )
                    return
            if latest.end_time <= (downstream_start or 0.0):
                if upstream_id in _PER_TABLE_UPSTREAMS and bronze_table:
                    # BLD-4 review R1 SHOULD-FIX 1: name the table in the stale anchor reason
                    yield SkipReason(
                        f"upstream {upstream_id!r} has no SUCCESS run that loaded "
                        f"{bronze_table!r} after the downstream's most-recent "
                        f"start ({downstream_start}); this upstream run "
                        f"({upstream_run.run_id}) is stale"
                    )
                    return
                yield SkipReason(
                    f"upstream {upstream_id!r} has no SUCCESS run after the "
                    f"downstream's most-recent start ({downstream_start}); "
                    f"this upstream run ({upstream_run.run_id}) is stale"
                )
                return
            latest_success_ids.append(latest.dagster_run.run_id)
        # ALL upstreams have a fresh SUCCESS run -> one RunRequest,
        # keyed on the SORTED tuple of those upstream run ids. The
        # `run_key` is a string the daemon dedups, so two ticks that
        # see the same set of upstreams ask for the same downstream
        # launch exactly once.
        joined = ",".join(sorted(latest_success_ids))
        tags = (
            {REUPLOAD_ROOT_TAG: reupload_root, REUPLOAD_TABLE_TAG: reupload_table}
            if reupload_root is not None and reupload_table is not None
            else None
        )
        # The run_key stays exactly as before: D5 adds tags, not a new
        # dedup key. A manual or scheduled upstream has no root and keeps
        # an untagged request.
        yield RunRequest(run_key=f"authored-deps:{joined}", tags=tags)

    return _dependency_sensor


def lag_sensor_name(pipeline_id: str) -> str:
    """BLD-2 review R1 SHOULD-FIX 14: build the sensor name with the same helper as the factory."""
    safe_id = _dagster_safe_name(pipeline_id)
    return f"authored__{safe_id}_lag"


def build_authored_lag_sensor(
    pipeline: dict[str, Any],
    authored_job: Any,
    allowed_jobs: list[Any] | None = None,
    cfg: AuthoredPipelineConfig | None = None,
) -> Any | None:
    """BLD-2 D6: one sensor per authored pipeline with a time-based target lag
    (`targetLag.kind == 'lag'`). Downstream lag pipelines (`targetLag.kind == 'downstream'`)
    do not poll: their refresh is requested when an upstream pipeline's check runs.

    A `paused` pipeline gets no sensor at all (as with the dependency sensor, F1.2 #57):
    the orchestrator preserves a sensor's RUNNING state across reloads, so a paused
    pipeline must not continue checking lag in the background.

    `minimum_interval_seconds=30`: checks run at most every 30 seconds to balance
    freshness responsiveness for short lag targets against the query cost of input tokens
    and ClickHouse content fingerprints across authored pipelines.
    """
    target_lag = pipeline.get("targetLag")
    if not isinstance(target_lag, dict) or target_lag.get("kind") != "lag":
        return None

    if pipeline.get("status") == "paused":
        return None

    pipeline_id = pipeline.get("id", "")
    sensor_name = lag_sensor_name(pipeline_id)

    # BLD-2 review R1 BLOCKER 2: give the sensor every job it may name
    jobs_to_attach = list(allowed_jobs) if allowed_jobs else [authored_job]
    if authored_job not in jobs_to_attach:
        jobs_to_attach.insert(0, authored_job)
    allowed_job_names = {j.name for j in jobs_to_attach}

    @sensor(
        name=sensor_name,
        jobs=jobs_to_attach,
        minimum_interval_seconds=30,
        default_status=DefaultSensorStatus.RUNNING,
    )
    def _lag_sensor(context: Any) -> Any:
        cfg_ = cfg or AuthoredPipelineConfig.from_env()
        if not cfg_.run_token:
            # BLD-2 review R2 SHOULD-FIX 12: log once why no checks happen when run token unset
            cursor = getattr(context, "cursor", None)
            if cursor != "token_unset_warned":
                context.log.warning(
                    f"Target lag check for pipeline {pipeline_id!r}: DISPAR_RUN_TOKEN is unset; no lag checks will run"
                )
                if hasattr(context, "update_cursor"):
                    context.update_cursor("token_unset_warned")
            return None

        url = f"{cfg_.api_url}/api/pipelines/runnable/{pipeline_id}/lag-check"
        try:
            resp = requests.post(
                url,
                headers=_headers(cfg_),
                timeout=10,
            )
        except requests.RequestException as exc:
            # D6: transport error is skipped for this tick (next tick asks again); never raises.
            context.log.warning(
                f"Target lag check for pipeline {pipeline_id!r} transport failure ({exc}); skipping tick"
            )
            return None

        if 400 <= resp.status_code < 500:
            # D6: 4xx is logged and skipped
            context.log.warning(
                f"Target lag check for pipeline {pipeline_id!r} returned {resp.status_code} ({resp.text}); skipping tick"
            )
            return None

        if resp.status_code >= 500:
            # D6: 5xx is skipped for this tick
            context.log.warning(
                f"Target lag check for pipeline {pipeline_id!r} returned server error {resp.status_code}; skipping tick"
            )
            return None

        try:
            body = resp.json()
        except ValueError as exc:
            context.log.warning(
                f"Target lag check for pipeline {pipeline_id!r} returned non-JSON response ({exc}); skipping tick"
            )
            return None

        decision = body.get("decision")
        if decision == "run":
            # BLD-2 review R1 BLOCKER 2: use body['jobName'] and validate against allowed jobs
            run_key = body.get("runKey")
            target_job_name = body.get("jobName")
            if not run_key:
                context.log.warning(
                    f"Target lag check for pipeline {pipeline_id!r} returned decision 'run' without runKey; skipping tick"
                )
                return None
            if not target_job_name or target_job_name not in allowed_job_names:
                context.log.warning(
                    f"Target lag check for pipeline {pipeline_id!r} returned unexpected jobName {target_job_name!r} "
                    f"(allowed: {sorted(allowed_job_names)}); skipping tick"
                )
                return None
            yield RunRequest(run_key=run_key, job_name=target_job_name)

    return _lag_sensor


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

    A published table is an output of its pipeline everywhere the product asks
    "which pipeline writes this table" — the lag sensors and the re-upload
    chain below match through this, not through `_pipeline_target` alone, so a
    pipeline reading a published table follows the pipeline that writes it.
    Zones are canonicalised (`gold` is served as `serving`) the way every other
    table name in this module is, and a published entry the payload does not
    describe as `{zone, table}` is skipped rather than guessed at.
    """
    outputs = [_pipeline_target(p)]
    defn = p.get("definition") or {}
    published = defn.get("published")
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

    `definition.inputs` is the shape; a payload that predates it (or a stored
    row the backfill never reached) falls back to `source`, then to
    `sourceZone`/`sourceTable` — the same fallback the store's own
    `input_tables_of` makes. A pipeline with two inputs must be watched at
    both: the lag sensor below attaches a downstream pipeline that produces
    the SECOND one too, or that pipeline never runs.
    """
    defn = p.get("definition") or {}
    tables = [
        f"{_canonical_clickhouse_zone(str(i.get('zone')))}.{i.get('table')}"
        for i in (defn.get("inputs") or [])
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
    """
    if pipeline.get("targetLag") is not None:
        return None
    if FILE_INGEST_JOB not in _pipeline_depends_on(pipeline):
        return None
    definition = pipeline.get("definition") or {}
    if definition.get("sourceZone") == "bronze" and definition.get("sourceTable"):
        return str(definition["sourceTable"])
    inputs = definition.get("inputs")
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
    for pipeline in pipelines:
        pipeline_id = pipeline.get("id")
        if not isinstance(pipeline_id, str) or not pipeline_id:
            continue
        if pipeline.get("status") != "ready" or _pipeline_tenant(pipeline) is None:
            continue
        nodes[pipeline_id] = pipeline

    successors: dict[str, set[str]] = {pid: set() for pid in nodes}
    predecessors: dict[str, set[str]] = {pid: set() for pid in nodes}
    for upstream_id, upstream in nodes.items():
        # BLD-17 P8: a downstream pipeline reading any table this one writes —
        # its output or a published step — is downstream of it.
        outputs = _pipeline_outputs(upstream)
        if not outputs:
            continue
        for downstream_id, downstream in nodes.items():
            if upstream_id == downstream_id:
                continue
            if _pipeline_tenant(upstream) != _pipeline_tenant(downstream):
                continue
            sources = _pipeline_sources(downstream)
            if any(output in sources for output in outputs):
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
    tagged run; `_after` steps aside for the file load instead. Uses the
    same P1/P2/D4 helpers as `reupload_chain_graph`, never a second order.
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


def build_authored_lag_sensors(
    pipeline_jobs: list[tuple[dict[str, Any], Any]],
    cfg: AuthoredPipelineConfig | None = None,
) -> list[Any]:
    """One lag sensor per authored pipeline with a time-based target lag.
    BLD-2 review R2 SHOULD-FIX 7: attach only jobs of downstream pipelines this pipeline actually reads
    (direct source/dependsOn or recursive chain in the same tenant).

    BLD-2 review R3 SHOULD-FIX 8: the tenant comes from the runnable payload's
    `tenantId` (`RunnablePipeline.tenant_id`). BLD-2 review R4 SHOULD-FIX 2
    sharpens it to the R3 decision: an unassigned pipeline's tenant is None
    and NULL links nothing, so a reading pipeline with no tenant matches no
    downstream at all — two unassigned pipelines are not a same-tenant
    pair, they are two pipelines without a sharing rule.

    Not attached: a downstream pipeline that P reads ONLY through the target
    table of a pipeline in P's `dependsOn` (an edge the API's chain walk
    follows, this one does not). If the API ever answers with such a U, the
    sensor fails closed with an "unexpected jobName" skip rather than running
    a job outside its allowed list.
    """
    sensors: list[Any] = []
    for pipeline, authored_job in pipeline_jobs:
        target_lag = pipeline.get("targetLag")
        if not isinstance(target_lag, dict) or target_lag.get("kind") != "lag":
            continue

        # Find downstream pipelines read by this pipeline (direct or transitive in same tenant)
        visited_ids: set[str] = set()
        queue = [pipeline]
        while queue:
            curr = queue.pop(0)
            curr_tenant = _pipeline_tenant(curr)
            # BLD-2 review R4 SHOULD-FIX 2: a tenant-less reading pipeline
            # links nothing — per R3, NULL tenant matches no membership, so
            # two unassigned pipelines never share a lag sensor.
            if curr_tenant is None:
                continue
            curr_sources = _pipeline_sources(curr)
            curr_deps = set(_pipeline_depends_on(curr))
            for other_p, other_j in pipeline_jobs:
                other_id = other_p.get("id", "")
                if not other_id or other_id in visited_ids or other_id == pipeline.get("id"):
                    continue
                other_lag = other_p.get("targetLag")
                if not isinstance(other_lag, dict) or other_lag.get("kind") != "downstream":
                    continue
                if _pipeline_tenant(other_p) != curr_tenant:
                    continue
                # BLD-17 P8: an upstream that writes this pipeline's input
                # as its output OR as a published step is upstream of it.
                other_outputs = _pipeline_outputs(other_p)
                if (
                    any(output in curr_sources for output in other_outputs)
                    or (other_id in curr_deps)
                ):
                    visited_ids.add(other_id)
                    queue.append(other_p)

        allowed = [authored_job] + [
            j for other_p, j in pipeline_jobs
            if other_p.get("id") in visited_ids and j.name != authored_job.name
        ]
        sensor_ = build_authored_lag_sensor(pipeline, authored_job, allowed_jobs=allowed, cfg=cfg)
        if sensor_ is not None:
            sensors.append(sensor_)
    return sensors


# Built at Dagster code-load time, same pattern `agent_run_schedules`
# (`agent_runs.py`) uses -- see `_fetch_authored_pipelines`'s doc comment
# for every way this degrades to empty lists without raising.
#
# Three plain assignments rather than tuple unpacking, so
# `ops/lint/check_intra_package_imports.py` (which reads module-level
# names statically) sees all four names `definitions.py` imports.
_authored_jobs_and_schedules_and_deps = build_authored_definitions()
authored_jobs = _authored_jobs_and_schedules_and_deps[0]
authored_schedules = _authored_jobs_and_schedules_and_deps[1]
_authored_pipeline_jobs = _authored_jobs_and_schedules_and_deps[2]
authored_dependency_sensors = build_authored_dependency_sensors(_authored_pipeline_jobs)
authored_lag_sensors = build_authored_lag_sensors(_authored_pipeline_jobs)
