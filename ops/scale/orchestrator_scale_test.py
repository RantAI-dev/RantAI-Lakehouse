#!/usr/bin/env python3
"""BLD-24 D4b (`LH-EXTRA-16`) orchestrator scale harness.

Verifies the constant-sensor (`O(1)` in fleet size) architecture at N = 1,000
authored pipelines in two explicit modes:

- `--mode local` (default, CI-safe, no live Docker stack required):
  Synthesizes N realistic authored pipelines (cron, targetLag, dependency, and
  Bronze re-upload chains), loads real Dagster `Definitions`, asserts constant
  3 authored sensors (`authored_lag_sensor`, `authored_dependency_sensor`,
  `authored_chain_sensor`), and benchmarks:
    1. Authored job + schedule factory build time
    2. Real Dagster `Definitions(...).get_repository_def().load_all_definitions()`
    3. Re-upload chain graph construction (`O(N + E)`)
    4. `authored_dependency_sensor` idle & active tick latency + query count
    5. `authored_chain_sensor` idle & active tick latency + query count
    6. `authored_lag_sensor` single-tick latency + HTTP call count

- `--mode compose` (live stack benchmark against a running Docker Compose stack):
  Connects to `API_URL` and `DAGSTER_URL`, verifies `/api/health`, inspects
  live Dagster GraphQL sensor inventory (asserting constant 3 authored sensors),
  times `GET /api/pipelines/runnable` + `GET /api/pipelines/runnable/triggers`,
  and only with `--include-lag-checks` also posts the live
  `POST /api/pipelines/runnable/lag-checks` batch (which may launch real
  pipeline runs). Never fabricates results if the stack is down.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import time
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from unittest import mock

# Ensure `dagster/` is importable when run from repo root.
_REPO_ROOT = Path(__file__).resolve().parents[2]
_DAGSTER_DIR = _REPO_ROOT / "dagster"
if str(_DAGSTER_DIR) not in sys.path:
    sys.path.insert(0, str(_DAGSTER_DIR))


def _synthesize_fleet(count: int) -> list[dict[str, Any]]:
    """Build `count` realistic ready authored pipelines spanning all 4 trigger
    patterns: cron, targetLag, dependsOn, and 2-hop Bronze re-upload chains."""
    n_cron = int(count * 0.30)
    n_lag = int(count * 0.30)
    n_dep = int(count * 0.20)
    n_chain_pairs = max(0, (count - n_cron - n_lag - n_dep) // 2)
    remainder = count - (n_cron + n_lag + n_dep + 2 * n_chain_pairs)
    n_cron += remainder

    pipelines: list[dict[str, Any]] = []

    for i in range(n_cron):
        pipelines.append(
            {
                "id": f"pl-scale-cron-{i:04d}",
                "tenantId": "t-scale",
                "status": "ready",
                "schedule": "0 * * * *",
                "dependsOn": [],
                "targetLag": None,
                "definition": {
                    "sourceZone": "silver",
                    "sourceTable": f"src_cron_{i:04d}",
                    "targetZone": "serving",
                    "targetTable": f"out_cron_{i:04d}",
                    "transforms": ["select(id)"],
                    "inputs": [{"zone": "silver", "table": f"src_cron_{i:04d}"}],
                    "fbicEnabled": False,
                    "maxRetries": 2,
                },
            }
        )

    for i in range(n_lag):
        pipelines.append(
            {
                "id": f"pl-scale-lag-{i:04d}",
                "tenantId": "t-scale",
                "status": "ready",
                "schedule": None,
                "dependsOn": [],
                "targetLag": {"kind": "lag", "minutes": 5},
                "definition": {
                    "sourceZone": "silver",
                    "sourceTable": f"src_lag_{i:04d}",
                    "targetZone": "serving",
                    "targetTable": f"out_lag_{i:04d}",
                    "transforms": ["select(id)"],
                    "inputs": [{"zone": "silver", "table": f"src_lag_{i:04d}"}],
                    "fbicEnabled": False,
                    "maxRetries": 2,
                },
            }
        )

    for i in range(n_dep):
        upstream = f"pl-scale-cron-{i % max(1, n_cron):04d}"
        pipelines.append(
            {
                "id": f"pl-scale-dep-{i:04d}",
                "tenantId": "t-scale",
                "status": "ready",
                "schedule": None,
                "dependsOn": [upstream],
                "targetLag": None,
                "definition": {
                    "sourceZone": "serving",
                    "sourceTable": f"out_cron_{i % max(1, n_cron):04d}",
                    "targetZone": "serving",
                    "targetTable": f"out_dep_{i:04d}",
                    "transforms": ["select(id)"],
                    "inputs": [
                        {"zone": "serving", "table": f"out_cron_{i % max(1, n_cron):04d}"}
                    ],
                    "fbicEnabled": False,
                    "maxRetries": 2,
                },
            }
        )

    for i in range(n_chain_pairs):
        bronze_table = f"raw_orders_{i:04d}"
        silver_table = f"clean_orders_{i:04d}"
        pipelines.append(
            {
                "id": f"pl-scale-first-{i:04d}",
                "tenantId": "t-scale",
                "status": "ready",
                "schedule": None,
                "dependsOn": ["file_ingest_job"],
                "targetLag": None,
                "definition": {
                    "sourceZone": "bronze",
                    "sourceTable": bronze_table,
                    "targetZone": "silver",
                    "targetTable": silver_table,
                    "transforms": ["select(id)"],
                    "inputs": [{"zone": "bronze", "table": bronze_table}],
                    "fbicEnabled": False,
                    "maxRetries": 2,
                },
            }
        )
        pipelines.append(
            {
                "id": f"pl-scale-gold-{i:04d}",
                "tenantId": "t-scale",
                "status": "ready",
                "schedule": None,
                "dependsOn": [],
                "targetLag": None,
                "definition": {
                    "sourceZone": "silver",
                    "sourceTable": silver_table,
                    "targetZone": "serving",
                    "targetTable": f"gold_orders_{i:04d}",
                    "transforms": ["select(id)"],
                    "inputs": [{"zone": "silver", "table": silver_table}],
                    "fbicEnabled": False,
                    "maxRetries": 2,
                },
            }
        )

    return pipelines


class _ScaleStubInstance:
    """In-memory DagsterInstance stand-in counting every `get_run_records` call."""

    def __init__(self, records: list[Any] | None = None) -> None:
        self._records = list(records or [])
        self.query_count = 0

    def get_run_records(
        self,
        filters: Any = None,
        limit: int | None = None,
        **_kwargs: Any,
    ) -> list[Any]:
        self.query_count += 1
        out = self._records
        if filters is not None:
            if getattr(filters, "job_name", None):
                out = [r for r in out if r.dagster_run.job_name == filters.job_name]
            if getattr(filters, "statuses", None):
                allowed = set(filters.statuses)
                out = [r for r in out if r.dagster_run.status in allowed]
            if getattr(filters, "tags", None):
                req_tags = filters.tags
                out = [
                    r
                    for r in out
                    if all(
                        (getattr(r.dagster_run, "tags", None) or {}).get(k) == v
                        for k, v in req_tags.items()
                    )
                ]
            if getattr(filters, "updated_after", None) is not None:
                cutoff = filters.updated_after.timestamp()
                out = [r for r in out if (r.end_time or 0.0) >= cutoff]
        if limit is not None:
            out = out[:limit]
        return out


class _ScaleStubContext:
    def __init__(self, instance: _ScaleStubInstance, cursor: str | None = None) -> None:
        self.instance = instance
        self.cursor = cursor
        self.log = SimpleNamespace(warning=lambda _m: None, info=lambda _m: None)

    def update_cursor(self, new_cursor: str) -> None:
        self.cursor = new_cursor


def run_local(pipeline_count: int) -> dict[str, Any]:
    from dagster import DagsterRunStatus, Definitions, RunRequest, SkipReason

    from dispar_orchestrate import authored_factory, reupload_chain

    fleet = _synthesize_fleet(pipeline_count)
    cfg = authored_factory.AuthoredPipelineConfig(
        api_url="http://api.local.invalid",
        run_token="scale-test-token",
    )

    resp = mock.Mock(status_code=200)
    resp.raise_for_status.return_value = None
    resp.json.return_value = {"pipelines": fleet}

    t0 = time.perf_counter()
    with mock.patch.object(authored_factory.requests, "get", return_value=resp):
        jobs, schedules, _deps = authored_factory.build_authored_definitions(cfg)
    factory_build_ms = (time.perf_counter() - t0) * 1000.0

    t0 = time.perf_counter()
    lag_sensor = authored_factory.build_authored_lag_sensor(jobs, cfg=cfg)
    dep_sensor = authored_factory.build_authored_dependency_sensor(jobs, cfg=cfg)
    chain_sensor = reupload_chain.build_authored_chain_sensor(jobs, cfg=cfg)
    sensors = [lag_sensor, dep_sensor, chain_sensor]
    sensor_build_ms = (time.perf_counter() - t0) * 1000.0

    sensor_names = sorted(s.name for s in sensors)
    expected_sensors = [
        "authored_chain_sensor",
        "authored_dependency_sensor",
        "authored_lag_sensor",
    ]
    if sensor_names != expected_sensors:
        raise AssertionError(f"Expected constant 3 authored sensors {expected_sensors}, got {sensor_names}")

    t0 = time.perf_counter()
    defs = Definitions(jobs=jobs, schedules=schedules, sensors=sensors)
    repo = defs.get_repository_def()
    repo.load_all_definitions()
    definitions_load_ms = (time.perf_counter() - t0) * 1000.0

    t0 = time.perf_counter()
    graph = authored_factory.reupload_chain_graph(fleet)
    first_entries = authored_factory.reupload_first_pipeline_entries(fleet)
    chain_graph_ms = (time.perf_counter() - t0) * 1000.0

    # 1. Dependency sensor idle tick at N pipelines.
    dep_idle_instance = _ScaleStubInstance([])
    dep_idle_ctx = _ScaleStubContext(dep_idle_instance, cursor='{"floor": 100.0}')
    t0 = time.perf_counter()
    with (
        mock.patch.object(authored_factory, "_fetch_runnable_triggers", return_value=fleet),
        mock.patch.object(authored_factory, "_post_trigger_checks", return_value=True),
    ):
        dep_idle_out = list(dep_sensor._raw_fn(dep_idle_ctx))
    dep_idle_ms = (time.perf_counter() - t0) * 1000.0
    if dep_idle_instance.query_count != 1:
        raise AssertionError(f"Expected 1 Dagster query on idle dep tick, got {dep_idle_instance.query_count}")
    if not (len(dep_idle_out) == 1 and isinstance(dep_idle_out[0], SkipReason)):
        raise AssertionError(f"Expected single SkipReason on idle dep tick, got {dep_idle_out}")

    # 2. Dependency sensor active tick (10 upstream cron successes).
    now = time.time()
    active_dep_records = [
        SimpleNamespace(
            dagster_run=SimpleNamespace(
                run_id=f"cron-run-{i}",
                job_name=f"authored__pl_scale_cron_{i:04d}",
                status=DagsterRunStatus.SUCCESS,
                tags={},
                run_config={},
            ),
            start_time=now - 20.0,
            end_time=now - 5.0,
        )
        for i in range(10)
    ]
    dep_active_instance = _ScaleStubInstance(active_dep_records)
    dep_active_ctx = _ScaleStubContext(dep_active_instance, cursor=json.dumps({"floor": now - 60.0}))
    t0 = time.perf_counter()
    with (
        mock.patch.object(authored_factory, "_fetch_runnable_triggers", return_value=fleet),
        mock.patch.object(authored_factory, "_post_trigger_checks", return_value=True),
    ):
        dep_active_out = list(dep_sensor._raw_fn(dep_active_ctx))
    dep_active_ms = (time.perf_counter() - t0) * 1000.0
    if not dep_active_out or not all(isinstance(x, RunRequest) for x in dep_active_out):
        raise AssertionError(f"Expected pure RunRequests on active dep tick, got {dep_active_out[:3]}")

    # 3. Chain sensor idle tick at N pipelines.
    chain_idle_instance = _ScaleStubInstance([])
    chain_idle_ctx = _ScaleStubContext(chain_idle_instance, cursor='{"floor": 100.0, "settled": {}}')
    t0 = time.perf_counter()
    with (
        mock.patch.object(reupload_chain, "_fetch_runnable_triggers", return_value=fleet),
        mock.patch.object(reupload_chain, "_post_trigger_checks", return_value=True),
        mock.patch.object(reupload_chain, "_post_chain_step", return_value=True),
    ):
        chain_idle_out = list(chain_sensor._raw_fn(chain_idle_ctx))
    chain_idle_ms = (time.perf_counter() - t0) * 1000.0
    if chain_idle_instance.query_count != 1:
        raise AssertionError(
            f"Expected 1 Dagster query on idle chain tick, got {chain_idle_instance.query_count}"
        )
    if not (len(chain_idle_out) == 1 and isinstance(chain_idle_out[0], SkipReason)):
        raise AssertionError(f"Expected single SkipReason on idle chain tick, got {chain_idle_out}")

    # 4. Chain sensor active tick (1 Bronze re-upload).
    reupload_record = SimpleNamespace(
        dagster_run=SimpleNamespace(
            run_id="root-scale-0",
            job_name=authored_factory.FILE_INGEST_JOB,
            status=DagsterRunStatus.SUCCESS,
            tags={},
            run_config={
                "ops": {
                    "ingest_uploaded_file": {
                        "config": {"bronze_table_name": "raw_orders_0000"}
                    }
                }
            },
        ),
        start_time=now - 15.0,
        end_time=now - 5.0,
    )
    chain_active_instance = _ScaleStubInstance([reupload_record])
    chain_active_ctx = _ScaleStubContext(
        chain_active_instance, cursor=json.dumps({"floor": now - 60.0, "settled": {}})
    )
    t0 = time.perf_counter()
    with (
        mock.patch.object(reupload_chain, "_fetch_runnable_triggers", return_value=fleet),
        mock.patch.object(reupload_chain, "_post_trigger_checks", return_value=True),
        mock.patch.object(reupload_chain, "_post_chain_step", return_value=True),
    ):
        chain_active_out = list(chain_sensor._raw_fn(chain_active_ctx))
    chain_active_ms = (time.perf_counter() - t0) * 1000.0
    if chain_active_instance.query_count != 4:
        raise AssertionError(
            f"Expected 4 Dagster queries (3 global + 1 root) on active chain tick, got {chain_active_instance.query_count}"
        )
    if not (
        len(chain_active_out) == 1
        and isinstance(chain_active_out[0], RunRequest)
        and chain_active_out[0].job_name == "authored__pl_scale_first_0000"
    ):
        raise AssertionError(f"Expected starter RunRequest for chain 0, got {chain_active_out}")

    # 5. Lag sensor single-tick benchmark (10 due lag pipelines).
    lag_resp = mock.Mock(status_code=200)
    lag_resp.raise_for_status.return_value = None
    lag_resp.json.return_value = {
        "checked": int(pipeline_count * 0.30),
        "waiting": int(pipeline_count * 0.30) - 10,
        "decisions": [
            {
                "pipelineId": f"pl-scale-lag-{i:04d}",
                "jobName": f"authored__pl_scale_lag_{i:04d}",
                "decision": "run",
                "reason": "stale",
                "runKey": f"lag:pl-scale-lag-{i:04d}:1",
            }
            for i in range(10)
        ],
    }
    lag_ctx = _ScaleStubContext(_ScaleStubInstance([]))
    t0 = time.perf_counter()
    with mock.patch.object(authored_factory.requests, "post", return_value=lag_resp) as mock_post:
        lag_out = list(lag_sensor._raw_fn(lag_ctx))
    lag_tick_ms = (time.perf_counter() - t0) * 1000.0
    if mock_post.call_count != 1 or len(lag_out) != 10:
        raise AssertionError(
            f"Expected 1 HTTP call and 10 RunRequests from lag sensor, got calls={mock_post.call_count} out={len(lag_out)}"
        )

    return {
        "mode": "local",
        "pipeline_count": len(fleet),
        "job_count": len(jobs),
        "schedule_count": len(schedules),
        "authored_sensor_count": len(sensors),
        "authored_sensors": sensor_names,
        "reupload_chain_starters": len(first_entries),
        "reupload_chain_downstream": len(graph),
        "timings_ms": {
            "factory_build_ms": round(factory_build_ms, 2),
            "sensor_build_ms": round(sensor_build_ms, 2),
            "definitions_load_ms": round(definitions_load_ms, 2),
            "chain_graph_build_ms": round(chain_graph_ms, 2),
            "dep_sensor_idle_tick_ms": round(dep_idle_ms, 2),
            "dep_sensor_active_tick_ms": round(dep_active_ms, 2),
            "chain_sensor_idle_tick_ms": round(chain_idle_ms, 2),
            "chain_sensor_active_tick_ms": round(chain_active_ms, 2),
            "lag_sensor_tick_ms": round(lag_tick_ms, 2),
        },
        "queries": {
            "dep_sensor_idle_queries": dep_idle_instance.query_count,
            "dep_sensor_active_queries": dep_active_instance.query_count,
            "dep_sensor_active_launches": len(dep_active_out),
            "chain_sensor_idle_queries": chain_idle_instance.query_count,
            "chain_sensor_active_queries": chain_active_instance.query_count,
            "chain_sensor_active_launches": len(chain_active_out),
            "lag_sensor_http_calls": mock_post.call_count,
            "lag_sensor_launches": len(lag_out),
        },
    }


def run_compose(
    api_url: str,
    dagster_url: str,
    token: str,
    *,
    include_lag_checks: bool = False,
) -> dict[str, Any]:
    import requests

    api = api_url.rstrip("/")
    dagster = dagster_url.rstrip("/")
    headers = {"Authorization": f"Bearer {token}", "x-run-token": token} if token else {}

    t0 = time.perf_counter()
    health_resp = requests.get(f"{api}/api/health", timeout=10)
    health_resp.raise_for_status()
    health_ms = (time.perf_counter() - t0) * 1000.0
    health_body = health_resp.json()

    t0 = time.perf_counter()
    runnable_resp = requests.get(f"{api}/api/pipelines/runnable", headers=headers, timeout=30)
    runnable_resp.raise_for_status()
    runnable_ms = (time.perf_counter() - t0) * 1000.0
    runnable_count = len(runnable_resp.json().get("pipelines", []))

    t0 = time.perf_counter()
    triggers_resp = requests.get(f"{api}/api/pipelines/runnable/triggers", headers=headers, timeout=30)
    triggers_resp.raise_for_status()
    triggers_ms = (time.perf_counter() - t0) * 1000.0
    triggers_count = len(triggers_resp.json().get("pipelines", []))

    # BLD-28 (PR #819 Opus review): the live lag-checks endpoint evaluates
    # every active pipeline and may launch real runs, so it is opt-in only.
    lag_ms: float | None = None
    if include_lag_checks:
        t0 = time.perf_counter()
        lag_resp = requests.post(
            f"{api}/api/pipelines/runnable/lag-checks",
            headers=headers,
            json={},
            timeout=30,
        )
        lag_resp.raise_for_status()
        lag_ms = (time.perf_counter() - t0) * 1000.0

    # Query Dagster GraphQL for active sensor names and verify constant 3 authored sensors.
    gql_query = """
    query {
      repositoriesOrError {
        ... on RepositoryConnection {
          nodes {
            name
            sensors { name sensorState { status } }
            schedules { name }
            jobs { name }
          }
        }
      }
    }
    """
    t0 = time.perf_counter()
    gql_resp = requests.post(f"{dagster}/graphql", json={"query": gql_query}, timeout=15)
    gql_resp.raise_for_status()
    gql_ms = (time.perf_counter() - t0) * 1000.0
    nodes = gql_resp.json().get("data", {}).get("repositoriesOrError", {}).get("nodes", [])
    sensor_names = sorted(
        s["name"]
        for node in nodes
        for s in node.get("sensors", [])
        if s["name"].startswith("authored")
    )
    expected = [
        "authored_chain_sensor",
        "authored_dependency_sensor",
        "authored_lag_sensor",
    ]
    if sensor_names != expected:
        raise AssertionError(
            f"Live compose stack authored sensors mismatch: expected {expected}, got {sensor_names}"
        )

    return {
        "mode": "compose",
        "api_url": api,
        "dagster_url": dagster,
        "health_status": health_body.get("status"),
        "runnable_pipeline_count": runnable_count,
        "trigger_pipeline_count": triggers_count,
        "authored_sensor_count": len(sensor_names),
        "authored_sensors": sensor_names,
        "include_lag_checks": include_lag_checks,
        "lag_checks": (
            "ran"
            if include_lag_checks
            else "skipped (pass --include-lag-checks to run live lag-checks)"
        ),
        "timings_ms": {
            "health_ms": round(health_ms, 2),
            "runnable_ms": round(runnable_ms, 2),
            "triggers_ms": round(triggers_ms, 2),
            "lag_checks_ms": round(lag_ms, 2) if lag_ms is not None else None,
            "dagster_graphql_ms": round(gql_ms, 2),
        },
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="BLD-24 D4b orchestrator scale benchmark (--mode local or --mode compose)."
    )
    parser.add_argument(
        "--mode",
        choices=("local", "compose"),
        default="local",
        help="Run in-process local benchmark (default) or against a live compose stack.",
    )
    parser.add_argument(
        "--pipelines",
        type=int,
        default=1000,
        help="Number of authored pipelines to synthesize in --mode local (default: 1000).",
    )
    parser.add_argument(
        "--api-url",
        default=os.environ.get("API_URL", "http://127.0.0.1:8080"),
        help="Lakehouse API URL for --mode compose.",
    )
    parser.add_argument(
        "--dagster-url",
        default=os.environ.get("DAGSTER_URL", "http://127.0.0.1:3000"),
        help="Dagster webserver URL for --mode compose.",
    )
    parser.add_argument(
        "--token",
        default=os.environ.get("PIPELINE_RUN_TOKEN", ""),
        help="Orchestrator bearer token for --mode compose.",
    )
    parser.add_argument(
        "--include-lag-checks",
        action="store_true",
        help=(
            "In --mode compose, also run POST /api/pipelines/runnable/lag-checks "
            "(may launch real pipeline runs). Off by default."
        ),
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Emit raw JSON output only.",
    )
    args = parser.parse_args(argv)

    if args.mode == "local":
        result = run_local(args.pipelines)
    else:
        result = run_compose(
            args.api_url,
            args.dagster_url,
            args.token,
            include_lag_checks=args.include_lag_checks,
        )

    if args.json:
        print(json.dumps(result, indent=2, sort_keys=True))
    else:
        print(f"BLD-24 D4b orchestrator scale test ({result['mode']}): PASS")
        print(json.dumps(result, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
