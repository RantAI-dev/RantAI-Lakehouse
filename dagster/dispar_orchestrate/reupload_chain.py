"""Consolidated polling sensor that runs the pipelines downstream of a re-upload
(`BLD-14`, `DEC-22`, D5-D9; planner defaults P1-P10; consolidated in `BLD-24`
D4b / `LH-EXTRA-16`). The user asked for "run again after this table is
re-uploaded" to include what the first pipelines feed: a Silver to Gold
pipeline must follow the Silver run.

Why a polling `@sensor` and not a `run_status_sensor`: a chain has to see
both a failed parent (a FAILURE run) and a diamond where two parents must
both succeed before the join runs. One run-status event cannot express
either fact; only a tick that reads every parent's state can. It also has
to record WHY a pipeline did not run, which the run-status path cannot do
for a pipeline that never got a run at all (D8). The record is posted on
the tick AFTER the launch, because a run's id exists only once Dagster has
accepted the `RunRequest`.

BLD-24 D4b (`LH-EXTRA-16`): ONE consolidated `authored_chain_sensor` for the
entire fleet (replacing N per-pipeline `authored__<id>_chain` sensors), every
30 seconds, `default_status=RUNNING` so the single shared sensor starts
automatically without manual toggling. On every tick it fetches the live
`ready` trigger graph from `GET /api/pipelines/runnable/triggers` (paused and
draft pipelines are excluded live without code-location reload), evaluates
every active chain pipeline in memory with constant-in-N Dagster storage
queries, posts settled chain steps to `/api/pipelines/runnable/{id}/chain-step`,
and batch-posts per-pipeline tick summaries to
`POST /api/pipelines/runnable/trigger-checks`.

BLD-14 review R2's fix is OPTION A: the chain sensor owns the FIRST
pipeline's launch too, with the same `run_key` per re-upload and pipeline,
and `authored_dependency_sensor` steps aside for a file load whose table
starts a chain. A newer load ending while an older first run is queued still
gets its own tagged run, so downstream pipelines never wait on a re-upload
that was silently dropped.

BLD-14 G9 (real gate run 44771928694): Dagster's daemon rejects a tick that
yields both a `RunRequest` and a `SkipReason`. A tick that launches anything
therefore yields only its `RunRequest`s; the reasons why other roots waited
go to the log. A tick that launches nothing yields exactly one `SkipReason`.

This module imports from `authored_factory`, never the reverse: the graph
and the wire helpers live there, and this file only turns them into the
consolidated chain sensor.
"""

from __future__ import annotations

import json
import logging
import math
import time
from collections.abc import Callable
from dataclasses import dataclass
from datetime import datetime, timezone
from typing import Any

import requests
from dagster import (
    DagsterRunStatus,
    DefaultSensorStatus,
    RunRequest,
    RunsFilter,
    SkipReason,
    sensor,
)

from dispar_orchestrate import module_gate, pipeline_events
from dispar_orchestrate.authored_factory import (
    CHAIN_WAIT_LIMIT_SECONDS,
    FILE_INGEST_JOB,
    FILE_INGEST_OP_CONFIG,
    REUPLOAD_ROOT_TAG,
    REUPLOAD_TABLE_TAG,
    TRIGGER_TAG,
    AuthoredPipelineConfig,
    ChainEntry,
    _dagster_safe_name,
    _fetch_runnable_triggers,
    _log_warning,
    _post_trigger_checks,
    _record_runs_downstream,
    _run_config_value,
    authored_jobs,
    reupload_chain_graph,
    reupload_first_pipeline_entries,
)
from dispar_orchestrate.iso_timestamp import parse_iso_z_timestamp

_LOGGER = logging.getLogger(__name__)
AUTHORED_CHAIN_SENSOR_NAME = "authored_chain_sensor"
CHAIN_TRIGGER_VALUE = "chain"
CHAIN_STEP_PATH = "/api/pipelines/runnable/{id}/chain-step"
SETTLED_LIMIT = 100
# PR #819 G9 failure / BLD-14 P10: 3-minute grace window covering Dagster
# code-location reload latency after creating a new pipeline so a fast
# re-upload finishing between creation and the first 30s tick is never
# swallowed, while older drafts activated or paused pipelines resumed later
# anchor to `now` and ignore historical uploads.
NEW_PIPELINE_CREATED_GRACE_SECONDS = 180.0


@dataclass(frozen=True)
class Root:
    """One re-upload: the `file_ingest_job` run and the table it loaded."""

    run_id: str
    table: str
    end_time: float


@dataclass(frozen=True)
class RunInfo:
    """The one fact `decide` needs about a run tagged with a root."""

    run_id: str
    status: str
    in_flight: bool = False


@dataclass(frozen=True)
class Lookups:
    """The three questions the pure decider asks about one re-upload."""

    pipeline_id: str
    run_for_tag: Callable[[str, str], RunInfo | None]
    newer_root: Callable[[str, str], bool]
    in_flight: Callable[[str], bool]


@dataclass(frozen=True)
class Decision:
    """What one (re-upload, pipeline) pair should do on this tick."""

    action: str  # "run", "record" or "wait"
    outcome: str | None = None
    reason: str | None = None
    cause: str | None = None
    run_id: str | None = None
    run_key: str | None = None
    tags: dict[str, str] | None = None
    detail: str | None = None


def decide(root: Root, entry: ChainEntry, lookups: Lookups, now: float) -> Decision:
    """One pipeline's decision for one re-upload, in the order of D9/P4/P5.

    A run already tagged with this root settles the `started` record; a
    newer root of the same table supersedes an older one that has not
    launched; a failed or cancelled ancestor is the cause; otherwise every
    parent must have a SUCCESS run before this pipeline launches, and it
    never launches twice at once (P4). Waiting past the authored run limit
    records `wait_expired` naming the first parent without SUCCESS (P5).
    """
    own = lookups.run_for_tag(lookups.pipeline_id, root.run_id)
    if own is not None:
        return Decision(action="record", outcome="started", run_id=own.run_id)
    if lookups.newer_root(root.table, root.run_id):
        return Decision(action="record", outcome="superseded")

    failed: Decision | None = None
    for ancestor in entry.ancestors:
        run = lookups.run_for_tag(ancestor, root.run_id)
        if run is not None and run.status == "FAILURE":
            failed = Decision(
                action="record",
                outcome="not_run",
                reason="upstream_failed",
                cause=ancestor,
            )
            break
        if run is not None and run.status == "CANCELED":
            failed = Decision(
                action="record",
                outcome="not_run",
                reason="upstream_cancelled",
                cause=ancestor,
            )
            break
    if failed is not None:
        return failed

    parents = [lookups.run_for_tag(parent, root.run_id) for parent in entry.parents]
    if all(run is not None and run.status == "SUCCESS" for run in parents):
        if lookups.in_flight(lookups.pipeline_id):
            return Decision(action="wait", detail="a run is already queued or running")
        return Decision(
            action="run",
            run_key=f"reupload-chain:{root.run_id}:{lookups.pipeline_id}",
            tags={REUPLOAD_ROOT_TAG: root.run_id, REUPLOAD_TABLE_TAG: root.table},
        )

    if now - root.end_time > CHAIN_WAIT_LIMIT_SECONDS:
        first = next(
            parent
            for parent, run in zip(entry.parents, parents)
            if run is None or run.status != "SUCCESS"
        )
        return Decision(
            action="record",
            outcome="not_run",
            reason="wait_expired",
            cause=first,
        )
    return Decision(action="wait", detail="waiting for every parent of this re-upload")


def _post_chain_step(cfg: pipeline_events.PipelineEventsConfig, path: str, body: dict) -> bool:
    """POST one outcome with the same bounded retry as pipeline events.

    `pipeline_events._post_event` owns the retry primitives (`_retryable`,
    `_sleep`, `POST_ATTEMPTS`, `POST_TIMEOUT`) and this module reuses them;
    only the body differs (a chain step is not a `{runId, jobName}` event).
    Returns whether the API accepted the record; a failed post is logged
    by the caller and retried on the next tick, never raised.
    """
    for attempt in range(1, pipeline_events.POST_ATTEMPTS + 1):
        try:
            response = requests.post(
                f"{cfg.api_url}{path}",
                json=body,
                headers=pipeline_events._headers(cfg),
                timeout=pipeline_events.POST_TIMEOUT,
            )
            if module_gate.response_is_module_disabled(response):
                module_gate.log_module_disabled_once("pipelines", path)
                return True
            response.raise_for_status()
            return True
        except requests.RequestException as err:
            if attempt == pipeline_events.POST_ATTEMPTS or not pipeline_events._retryable(err):
                return False
            pipeline_events._sleep(pipeline_events.POST_PAUSE_SECONDS)
    return False


def _cursor(
    raw: str | None,
) -> tuple[float | None, dict[str, float] | None, dict[str, list[str]]]:
    """Parse the consolidated chain sensor cursor:
    `{"floor": float, "floors": {pid: float}, "settled": {pid: [root_id, ...]}}`.

    Returns `(None, None, {})` when absent or unparseable so the first tick
    sets the cutover floor without replaying historical re-uploads (BLD-14 P10).
    When `"floors"` is absent in a legacy cursor (e.g. pre-PR-#819 cursor or
    unit tests seeding `{"floor": 0.0, "settled": {}}`), returns `floors = None`
    so existing pipelines inherit `floor` cleanly.
    """
    if not raw:
        return None, None, {}
    try:
        value = json.loads(raw)
        if not isinstance(value, dict) or "floor" not in value:
            return None, None, {}
        raw_floor = value["floor"]
        if isinstance(raw_floor, bool):
            return None, None, {}
        floor = float(raw_floor)
        if not math.isfinite(floor):
            return None, None, {}

        floors: dict[str, float] | None = None
        if "floors" in value and isinstance(value["floors"], dict):
            floors = {}
            for pid, ts in value["floors"].items():
                if not isinstance(pid, str) or isinstance(ts, bool):
                    continue
                try:
                    ts_val = float(ts)
                except (ValueError, TypeError):
                    continue
                if math.isfinite(ts_val):
                    floors[pid] = ts_val

        raw_settled = value.get("settled")
        settled: dict[str, list[str]] = {}
        if isinstance(raw_settled, dict):
            for pid, items in raw_settled.items():
                if isinstance(pid, str) and isinstance(items, list):
                    settled[pid] = [str(item) for item in items][-SETTLED_LIMIT:]
        return floor, floors, settled
    except (ValueError, TypeError, KeyError):
        return None, None, {}


def _prune_settled(
    settled: dict[str, list[str]],
    entries_by_pipeline: dict[str, dict[str, ChainEntry]],
    open_root_ids: set[str],
) -> dict[str, list[str]]:
    """Keep only settled root ids still inside the active six-hour `open_roots`
    window and belonging to a currently active chain pipeline (`BLD-28` /
    PR #819 Opus review). A root that left the window can never be evaluated
    again, so keeping its id only lets the cursor grow."""
    pruned: dict[str, list[str]] = {}
    for pipeline_id, items in settled.items():
        if pipeline_id not in entries_by_pipeline:
            continue
        kept = [root_id for root_id in items if root_id in open_root_ids][-SETTLED_LIMIT:]
        if kept:
            pruned[pipeline_id] = kept
    return pruned


def _record_start_time(record: Any) -> float | None:
    """A run record's start time (Unix seconds), falling back to its creation
    or update timestamp for a queued run Dagster has not started yet."""
    for attr in ("start_time", "creation_time", "update_timestamp", "end_time"):
        value = getattr(record, attr, None)
        if isinstance(value, (int, float)) and not isinstance(value, bool):
            return float(value)
    return None


def _parse_trigger_created_at(raw: Any) -> float | None:
    """Parse a trigger row's `createdAt` field (RFC 3339 / ISO 8601 string or
    numeric Unix epoch seconds) into a finite POSIX timestamp, or `None`."""
    if raw is None or isinstance(raw, bool):
        return None
    if isinstance(raw, (int, float)):
        val = float(raw)
        return val if math.isfinite(val) else None
    if isinstance(raw, str):
        text = raw.strip()
        if not text:
            return None
        try:
            dt = parse_iso_z_timestamp(text)
        except ValueError:
            return None
        val = dt.timestamp()
        return val if math.isfinite(val) else None
    return None


def _pipeline_created_at(triggers: list[dict[str, Any]]) -> dict[str, float]:
    """Extract `{pipeline_id: created_at_epoch}` from runnable trigger rows."""
    result: dict[str, float] = {}
    for row in triggers:
        if not isinstance(row, dict):
            continue
        pid = row.get("id")
        if not isinstance(pid, str) or not pid:
            continue
        raw_ts = row.get("createdAt")
        if raw_ts is None:
            raw_ts = row.get("created_at")
        parsed = _parse_trigger_created_at(raw_ts)
        if parsed is not None:
            result[pid] = parsed
    return result


def _entries_by_pipeline(
    triggers: list[dict[str, Any]],
) -> dict[str, dict[str, ChainEntry]]:
    """Build `{pipeline_id: {bronze_table: ChainEntry}}` for every ready
    pipeline participating in any re-upload chain (first pipelines + downstream
    pipelines, including BLD-26 downstream `targetLag` pipelines)."""
    graph = reupload_chain_graph(triggers)
    first_entries = reupload_first_pipeline_entries(triggers)
    merged: dict[str, dict[str, ChainEntry]] = {}
    for pid in set(first_entries) | set(graph):
        entries = {**first_entries.get(pid, {}), **graph.get(pid, {})}
        if entries:
            merged[pid] = entries
    return merged


def build_authored_chain_sensor(
    jobs: list[Any],
    cfg: AuthoredPipelineConfig | None = None,
) -> Any:
    """BLD-24 D4b (`LH-EXTRA-16`): ONE consolidated polling Dagster sensor
    replacing per-pipeline `authored__<id>_chain` sensors so sensor daemon work
    stays `O(1)` regardless of fleet size.

    - `minimum_interval_seconds=30`: matches `authored_lag_sensor` and
      `authored_dependency_sensor`.
    - `default_status=DefaultSensorStatus.RUNNING`: the single shared sensor
      must run automatically at startup without manual toggling; pausing or
      resuming individual pipelines takes effect live via
      `GET /api/pipelines/runnable/triggers` (`status = 'ready'`).
    - Security invariant (`BLD-2` R1 BLOCKER 2): builds an explicit allowlist
      `{job.name: job}` from the loaded authored jobs and verifies EVERY target
      job name against that allowlist before emitting a `RunRequest`.
    - Never mixes `RunRequest` and `SkipReason` in one tick (`Dagster` raises
      `CheckError` if both are yielded).
    - Records per-pipeline tick summaries to
      `POST /api/pipelines/runnable/trigger-checks` (best-effort) alongside
      posting settled chain steps to `/api/pipelines/runnable/{id}/chain-step`.
    """
    allowed_jobs: dict[str, Any] = {}
    for job_def in jobs:
        job_name = getattr(job_def, "name", None)
        if isinstance(job_name, str) and job_name and job_name not in allowed_jobs:
            allowed_jobs[job_name] = job_def

    @sensor(
        name=AUTHORED_CHAIN_SENSOR_NAME,
        jobs=list(allowed_jobs.values()),
        minimum_interval_seconds=30,
        default_status=DefaultSensorStatus.RUNNING,
        description=(
            "Consolidated Bronze re-upload cascade sensor for all ready "
            "authored chain pipelines (BLD-14, BLD-24 D4b, BLD-26)."
        ),
    )
    def _authored_chain_sensor(context: Any) -> Any:
        cfg_ = cfg or AuthoredPipelineConfig.from_env()
        if not cfg_.run_token:
            cursor = getattr(context, "cursor", None)
            if cursor != "token_unset_warned":
                _LOGGER.warning(
                    "BLD-14: PIPELINE_RUN_TOKEN is unset; authored_chain_sensor will skip ticks"
                )
                if hasattr(context, "update_cursor"):
                    context.update_cursor("token_unset_warned")
            yield SkipReason("PIPELINE_RUN_TOKEN is unset; skipping re-upload chain check")
            return

        events_cfg = pipeline_events.PipelineEventsConfig(
            api_url=cfg_.api_url, run_token=cfg_.run_token
        )
        now = time.time()
        floor, parsed_floors, settled_by_pipeline = _cursor(getattr(context, "cursor", None))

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
                f"BLD-14: chain sensor failed fetching /api/pipelines/runnable/triggers ({exc}); skipping tick",
            )
            yield SkipReason("BLD-14: re-upload chain trigger graph unavailable; skipping tick")
            return

        entries_by_pipeline = _entries_by_pipeline(triggers)

        if floor is None:
            initial_floors = {pid: now for pid in entries_by_pipeline}
            if hasattr(context, "update_cursor"):
                context.update_cursor(
                    json.dumps({"floor": now, "floors": initial_floors, "settled": {}})
                )
            init_checks = [
                {
                    "pipelineId": pid,
                    "sensorKind": "chain",
                    "status": "SKIPPED",
                    "checkedAt": now,
                    "runId": None,
                    "skipReason": "BLD-14: the first tick sets the re-upload cursor floor",
                }
                for pid in sorted(entries_by_pipeline)
            ]
            _post_trigger_checks(cfg_, init_checks, context)
            yield SkipReason("BLD-14: the first tick sets the re-upload cursor floor")
            return

        if not entries_by_pipeline:
            # PR #819 G9 failure / BLD-14 P10: always persist `"floors": {}` on
            # idle ticks so pipelines created later are recognized as new and
            # receive their own per-pipeline floor rather than inheriting the
            # boot-time global floor.
            if hasattr(context, "update_cursor"):
                context.update_cursor(
                    json.dumps({"floor": floor, "floors": {}, "settled": {}})
                )
            yield SkipReason("BLD-14: no active re-upload chain pipelines")
            return

        # PR #819 G9 failure / BLD-14 P10: per-pipeline floors ensure a newly
        # created (or resumed) chain pipeline never replays historical
        # `file_ingest_job` uploads from before it existed. Pipelines created
        # within `NEW_PIPELINE_CREATED_GRACE_SECONDS` anchor to
        # `max(floor, created_at)` so a fast re-upload finishing before the
        # next 30s tick is not swallowed; older drafts or resumed paused
        # pipelines anchor to `now`.
        created_at_by_pipeline = _pipeline_created_at(triggers)
        if parsed_floors is None:
            floors_by_pipeline: dict[str, float] = {
                pid: floor for pid in entries_by_pipeline
            }
        else:
            floors_by_pipeline = {}
            for pid in entries_by_pipeline:
                if pid in parsed_floors:
                    floors_by_pipeline[pid] = parsed_floors[pid]
                else:
                    created_ts = created_at_by_pipeline.get(pid)
                    # BLD-28 (PR #819 Opus review): tolerate up to 5 s of
                    # clock skew when `createdAt` is slightly ahead of this
                    # sensor's clock, so a just-created pipeline still gets
                    # the new-pipeline grace instead of `floor = now`.
                    if (
                        created_ts is not None
                        and -5.0 <= (now - created_ts) <= NEW_PIPELINE_CREATED_GRACE_SECONDS
                    ):
                        floors_by_pipeline[pid] = max(floor, created_ts)
                    else:
                        floors_by_pipeline[pid] = now

        watched_tables: set[str] = {
            table for entries in entries_by_pipeline.values() for table in entries
        }

        # BLD-14 review R1 BLOCKER: find open re-uploads by the six-hour
        # window (P5) with no row cap, in ONE shared query across all chains.
        root_records = context.instance.get_run_records(
            filters=RunsFilter(
                job_name=FILE_INGEST_JOB,
                statuses=[DagsterRunStatus.SUCCESS],
                updated_after=datetime.fromtimestamp(
                    now - CHAIN_WAIT_LIMIT_SECONDS, tz=timezone.utc
                ),
            ),
        )

        open_roots: list[Root] = []
        for record in root_records:
            # BLD-37: a load whose Review-step option was off still supersedes
            # older open roots below (all_root_records is unfiltered), but it
            # never starts a downstream run or records a chain step itself.
            if not _record_runs_downstream(record):
                continue
            table = _run_config_value(record.dagster_run, FILE_INGEST_OP_CONFIG)
            end_time = record.end_time or 0.0
            if not table or table not in watched_tables or end_time < floor:
                continue
            open_roots.append(
                Root(run_id=record.dagster_run.run_id, table=table, end_time=end_time)
            )

        # BLD-28 (PR #819 Opus review): prune each pipeline's `settled` list
        # to root ids still present in the active six-hour `open_roots`
        # window so the cursor cannot accumulate historical root ids forever.
        open_root_ids = {root.run_id for root in open_roots}
        settled_by_pipeline = _prune_settled(
            settled_by_pipeline, entries_by_pipeline, open_root_ids
        )

        # Keep only roots that are still unsettled and at/after the floor for
        # at least one pipeline (PR #819 G9 failure / BLD-14 P10).
        active_open_roots = [
            root
            for root in open_roots
            if any(
                root.table in entries
                and root.end_time >= floors_by_pipeline.get(pid, floor)
                and root.run_id not in settled_by_pipeline.get(pid, ())
                for pid, entries in entries_by_pipeline.items()
            )
        ]

        if not active_open_roots:
            pruned_settled = _prune_settled(
                settled_by_pipeline, entries_by_pipeline, open_root_ids
            )
            if hasattr(context, "update_cursor"):
                context.update_cursor(
                    json.dumps(
                        {
                            "floor": floor,
                            "floors": floors_by_pipeline,
                            "settled": pruned_settled,
                        }
                    )
                )
            idle_checks = [
                {
                    "pipelineId": pid,
                    "sensorKind": "chain",
                    "status": "SKIPPED",
                    "checkedAt": now,
                    "runId": None,
                    "skipReason": "BLD-14: no re-upload in the window for this pipeline",
                }
                for pid in sorted(entries_by_pipeline)
            ]
            _post_trigger_checks(cfg_, idle_checks, context)
            yield SkipReason("BLD-14: no re-upload in the window for any chain pipeline")
            return

        # BLD-14 review R4: supersession compares against EVERY re-upload of
        # the table (finished/settled included), queried ONCE per tick.
        all_root_records = context.instance.get_run_records(
            filters=RunsFilter(
                job_name=FILE_INGEST_JOB,
                statuses=[DagsterRunStatus.SUCCESS],
            ),
        )
        newest_end_by_table: dict[str, float] = {}
        for record in all_root_records:
            table = _run_config_value(record.dagster_run, FILE_INGEST_OP_CONFIG)
            if not table or table not in watched_tables:
                continue
            end_time = record.end_time or 0.0
            if end_time > newest_end_by_table.get(table, -1.0):
                newest_end_by_table[table] = end_time

        # One global query for every recent authored/file-load run status:
        # in-flight jobs (P4), plus finished untagged runs so a downstream
        # `targetLag` pipeline launched by `authored_lag_sensor` (or another
        # sensor) can still be recognised as this re-upload's run and recorded
        # as `started` without launching a second tagged duplicate (BLD-37).
        in_flight_statuses = (
            DagsterRunStatus.QUEUED,
            DagsterRunStatus.NOT_STARTED,
            DagsterRunStatus.STARTED,
        )
        recent_records = context.instance.get_run_records(
            filters=RunsFilter(
                statuses=[
                    *in_flight_statuses,
                    DagsterRunStatus.SUCCESS,
                    DagsterRunStatus.FAILURE,
                    DagsterRunStatus.CANCELED,
                ],
                updated_after=datetime.fromtimestamp(
                    now - CHAIN_WAIT_LIMIT_SECONDS, tz=timezone.utc
                ),
            ),
        )
        in_flight_jobs: set[str] = set()
        job_for_pipeline = {
            pid: f"authored__{_dagster_safe_name(pid)}" for pid in entries_by_pipeline
        }
        pipeline_for_job = {job: pid for pid, job in job_for_pipeline.items()}
        fallback_by_job_and_root: dict[tuple[str, str], tuple[float, RunInfo]] = {}
        for record in recent_records:
            run = record.dagster_run
            job_name = getattr(run, "job_name", None)
            if not isinstance(job_name, str) or not job_name:
                continue
            status = run.status
            if status in in_flight_statuses:
                in_flight_jobs.add(job_name)
            pid = pipeline_for_job.get(job_name)
            if pid is None:
                continue
            tags = getattr(run, "tags", None) or {}
            # Root-tagged runs are matched exactly through the tagged query
            # below; never steal another root's run as a fallback.
            if tags.get(REUPLOAD_ROOT_TAG):
                continue
            started = _record_start_time(record)
            if started is None:
                continue
            entries = entries_by_pipeline[pid]
            candidates = [
                root
                for root in active_open_roots
                if root.table in entries and started >= root.end_time
            ]
            if not candidates:
                continue
            root = max(candidates, key=lambda item: item.end_time)
            key = (job_name, root.run_id)
            status_name = status.name if hasattr(status, "name") else str(status)
            info = RunInfo(
                run_id=run.run_id,
                status=status_name,
                in_flight=status in in_flight_statuses,
            )
            previous = fallback_by_job_and_root.get(key)
            if previous is None or started < previous[0]:
                fallback_by_job_and_root[key] = (started, info)

        # Query tagged chain runs ONCE per unique open root (independent of N).
        tagged_by_job_and_root: dict[tuple[str, str], RunInfo] = {}
        for root_id in sorted({root.run_id for root in active_open_roots}):
            tagged_records = context.instance.get_run_records(
                filters=RunsFilter(tags={REUPLOAD_ROOT_TAG: root_id}),
            )
            for record in tagged_records:
                tags = getattr(record.dagster_run, "tags", None) or {}
                if tags.get(REUPLOAD_TABLE_TAG) is None:
                    continue
                job_name = getattr(record.dagster_run, "job_name", None)
                if not isinstance(job_name, str) or not job_name:
                    continue
                key = (job_name, root_id)
                if key in tagged_by_job_and_root:
                    continue
                status = record.dagster_run.status
                tagged_by_job_and_root[key] = RunInfo(
                    run_id=record.dagster_run.run_id,
                    status=status.name if hasattr(status, "name") else str(status),
                    in_flight=status in in_flight_statuses,
                )

        def run_for_tag(pid: str, root_id: str) -> RunInfo | None:
            job_name = f"authored__{_dagster_safe_name(pid)}"
            tagged = tagged_by_job_and_root.get((job_name, root_id))
            if tagged is not None:
                return tagged
            fallback = fallback_by_job_and_root.get((job_name, root_id))
            return fallback[1] if fallback is not None else None

        def in_flight(pid: str) -> bool:
            return f"authored__{_dagster_safe_name(pid)}" in in_flight_jobs

        run_requests: list[RunRequest] = []
        trigger_checks: list[dict[str, Any]] = []
        all_waits: list[str] = []

        for pipeline_id in sorted(entries_by_pipeline):
            entries = entries_by_pipeline[pipeline_id]
            pipeline_settled = list(settled_by_pipeline.get(pipeline_id, []))
            pipeline_floor = floors_by_pipeline.get(pipeline_id, floor)
            pipeline_roots = [
                root
                for root in active_open_roots
                if root.table in entries
                and root.end_time >= pipeline_floor
                and root.run_id not in pipeline_settled
            ]
            # BLD-14 review R3: newest root first (P4), at most one launch per
            # pipeline per tick.
            pipeline_roots.sort(key=lambda root: root.end_time, reverse=True)

            if not pipeline_roots:
                trigger_checks.append(
                    {
                        "pipelineId": pipeline_id,
                        "sensorKind": "chain",
                        "status": "SKIPPED",
                        "checkedAt": now,
                        "runId": None,
                        "skipReason": "BLD-14: no re-upload in the window for this pipeline",
                    }
                )
                continue

            target_job_name = f"authored__{_dagster_safe_name(pipeline_id)}"
            launched_this_pipeline = False
            pipeline_waits: list[str] = []

            for root in pipeline_roots:
                entry = entries[root.table]
                lookups = Lookups(
                    pipeline_id=pipeline_id,
                    run_for_tag=run_for_tag,
                    newer_root=lambda table, _root_id, r=root: newest_end_by_table.get(
                        table, -1.0
                    )
                    > r.end_time,
                    in_flight=in_flight,
                )
                decision = decide(root, entry, lookups, now)
                if decision.action == "run" and launched_this_pipeline:
                    pipeline_waits.append(
                        f"{root.run_id}: waiting for the next tick after this tick's launch"
                    )
                elif decision.action == "run":
                    # CRITICAL SECURITY INVARIANT (BLD-2 R1 BLOCKER 2): verify EVERY
                    # target job name against the loaded authored jobs allowlist
                    # BEFORE emitting a RunRequest.
                    if target_job_name not in allowed_jobs:
                        reason = (
                            f"target job {target_job_name!r} is not in the loaded "
                            "authored jobs allowlist; skipping until code-location reload"
                        )
                        _log_warning(
                            context,
                            f"BLD-14: chain sensor for {pipeline_id!r}: {reason}",
                        )
                        pipeline_waits.append(f"{root.run_id}: {reason}")
                        continue
                    launched_this_pipeline = True
                    tags = {
                        **(decision.tags or {}),
                        TRIGGER_TAG: CHAIN_TRIGGER_VALUE,
                    }
                    run_requests.append(
                        RunRequest(
                            run_key=decision.run_key,
                            job_name=target_job_name,
                            tags=tags,
                        )
                    )
                    pipeline_waits.append(
                        f"{root.run_id}: launched; recording on the next tick"
                    )
                elif decision.action == "record":
                    body = {
                        "rootRunId": root.run_id,
                        "sourceTable": f"bronze.{root.table}",
                        "outcome": decision.outcome,
                        "reason": decision.reason,
                        "runId": decision.run_id,
                        "causePipelineId": decision.cause,
                    }
                    path = CHAIN_STEP_PATH.replace("{id}", pipeline_id)
                    accepted = _post_chain_step(events_cfg, path, body)
                    if accepted:
                        if root.run_id not in pipeline_settled:
                            pipeline_settled.append(root.run_id)
                        pipeline_waits.append(f"{root.run_id}: recorded {decision.outcome}")
                    else:
                        _LOGGER.warning(
                            "BLD-14: chain step for %s / %s was not accepted; retry next tick",
                            pipeline_id,
                            root.run_id,
                        )
                        pipeline_waits.append(
                            f"{root.run_id}: record not accepted, retrying"
                        )
                else:
                    pipeline_waits.append(f"{root.run_id}: {decision.detail}")

            settled_by_pipeline[pipeline_id] = pipeline_settled[-SETTLED_LIMIT:]
            if launched_this_pipeline:
                trigger_checks.append(
                    {
                        "pipelineId": pipeline_id,
                        "sensorKind": "chain",
                        "status": "SUCCESS",
                        "checkedAt": now,
                        "runId": None,
                        "skipReason": None,
                    }
                )
            else:
                reason = "; ".join(pipeline_waits) if pipeline_waits else "BLD-14: waiting"
                trigger_checks.append(
                    {
                        "pipelineId": pipeline_id,
                        "sensorKind": "chain",
                        "status": "SKIPPED",
                        "checkedAt": now,
                        "runId": None,
                        "skipReason": reason,
                    }
                )
            if pipeline_waits:
                all_waits.append(f"{pipeline_id}: {'; '.join(pipeline_waits)}")

        pruned_settled = _prune_settled(
            settled_by_pipeline, entries_by_pipeline, open_root_ids
        )
        if hasattr(context, "update_cursor"):
            context.update_cursor(
                json.dumps(
                    {
                        "floor": floor,
                        "floors": floors_by_pipeline,
                        "settled": pruned_settled,
                    }
                )
            )

        _post_trigger_checks(cfg_, trigger_checks, context)

        # BLD-14 G9: Dagster accepts either RunRequests or exactly one
        # SkipReason per evaluation, never both.
        if run_requests:
            if all_waits:
                _LOGGER.info("BLD-14: chain tick: %s", "; ".join(all_waits))
            yield from run_requests
            return

        if all_waits:
            yield SkipReason("; ".join(all_waits[:5]))
            return
        yield SkipReason("BLD-14: no re-upload in the window for any chain pipeline")

    return _authored_chain_sensor


# Code-load time, same pattern as `authored_factory`'s consolidated sensors:
# one plain assignment so `ops/lint/check_intra_package_imports.py` sees the
# name `definitions.py` imports.
authored_chain_sensor = build_authored_chain_sensor(authored_jobs)
