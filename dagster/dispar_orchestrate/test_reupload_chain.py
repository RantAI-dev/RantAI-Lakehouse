"""Tests for the pure re-upload chain graph and the polling chain sensor
(`BLD-14`, DEC-22, D3-D9). No Dagster instance and no network: the graph is
derived from plain wire payloads, and the sensor's poster is patched.

The graph tests are sentences about D3's order rule and P1/P2's exclusions.
The sensor tests pin each branch of `decide` and the cursor's "settle only
after the record was accepted" rule (D8, P4, P5, P10).
"""

from __future__ import annotations

from dispar_orchestrate.authored_factory import (
    FILE_INGEST_JOB,
    TRIGGER_TAG,
    ChainEntry,
    build_authored_dependency_sensor,
    reupload_chain_graph,
)


def pipeline(
    pipeline_id: str,
    *,
    target: str | None = None,
    inputs: list[tuple[str, str]] | None = None,
    tenant: str | None = "t1",
    status: str = "ready",
    depends_on: list[str] | None = None,
    target_lag: dict | None = None,
) -> dict:
    """One `GET /api/pipelines/runnable` row in the shape D3 reads."""
    definition: dict = {
        "inputs": [{"zone": zone, "table": table} for zone, table in (inputs or [])],
    }
    if target:
        zone, table = target.split(".", 1)
        definition["targetZone"] = zone
        definition["targetTable"] = table
    result: dict = {
        "id": pipeline_id,
        "tenantId": tenant,
        "status": status,
        "definition": definition,
        "dependsOn": depends_on or [],
    }
    if target_lag is not None:
        result["targetLag"] = target_lag
    return result


def first_pipeline(
    pipeline_id: str, table: str = "orders", *, target: str = "silver.orders_clean", **kwargs
) -> dict:
    fields: dict = {
        "target": target,
        "inputs": [("bronze", table)],
        "depends_on": [FILE_INGEST_JOB],
    }
    fields.update(kwargs)
    result = pipeline(pipeline_id, **fields)
    result["definition"]["sourceZone"] = "bronze"
    result["definition"]["sourceTable"] = table
    return result


def graph_for(*pipelines: dict) -> dict:
    return reupload_chain_graph(list(pipelines))


def test_a_downstream_pipeline_reading_a_published_table_follows_it_in_the_reupload_chain() -> None:
    """BLD-17 P8: a pipeline reading another's PUBLISHED table is downstream
    of it in the re-upload chain, exactly as if it read its target."""
    publisher = first_pipeline("pl-publisher")
    publisher["definition"]["published"] = [
        {"step": "paid", "zone": "silver", "table": "orders_paid"},
    ]
    reader = pipeline(
        "pl-reader",
        target="silver.reader_out",
        inputs=[("silver", "orders_paid")],
    )

    graph = graph_for(reader, publisher)

    entry = graph["pl-reader"]["orders"]
    assert entry.parents == ("pl-publisher",), entry
    assert entry.ancestors == ("pl-publisher",), entry


def test_a_gold_pipeline_reading_a_silver_output_is_after_it() -> None:
    silver = first_pipeline("pl-silver")
    gold = pipeline("pl-gold", target="gold.orders_daily", inputs=[("silver", "orders_clean")])

    graph = graph_for(gold, silver)

    entry = graph["pl-gold"]["orders"]
    assert entry.parents == ("pl-silver",)
    assert entry.ancestors == ("pl-silver",)
    assert "pl-silver" not in graph, "the first pipeline has no chain parent of its own"


def test_a_second_input_the_reupload_does_not_reach_is_not_a_parent() -> None:
    silver = first_pipeline("pl-silver")
    unrelated = pipeline("pl-unrelated", target="silver.other_clean")
    gold = pipeline(
        "pl-gold",
        target="gold.orders_daily",
        inputs=[("silver", "orders_clean"), ("silver", "other_clean")],
    )

    graph = graph_for(silver, unrelated, gold)

    entry = graph["pl-gold"]["orders"]
    assert entry.parents == ("pl-silver",)
    assert entry.ancestors == ("pl-silver",)


def test_a_diamond_waits_for_both_branches() -> None:
    first = first_pipeline("pl-first")
    left = pipeline("pl-left", target="silver.left", inputs=[("silver", "orders_clean")])
    right = pipeline("pl-right", target="silver.right", inputs=[("silver", "orders_clean")])
    join = pipeline("pl-join", target="gold.join", inputs=[("silver", "left"), ("silver", "right")])

    graph = graph_for(join, right, left, first)

    entry = graph["pl-join"]["orders"]
    assert entry.parents == ("pl-left", "pl-right")
    assert entry.ancestors == ("pl-first", "pl-left", "pl-right")


def test_another_tenants_pipeline_is_never_in_the_chain() -> None:
    silver = first_pipeline("pl-silver", tenant="t1")
    foreign_gold = pipeline(
        "pl-foreign-gold", target="gold.orders_daily", inputs=[("silver", "orders_clean")], tenant="t2"
    )
    own_gold = pipeline(
        "pl-own-gold", target="gold.orders_daily", inputs=[("silver", "orders_clean")], tenant="t1"
    )

    graph = graph_for(silver, foreign_gold, own_gold)

    assert "pl-foreign-gold" not in graph
    assert graph["pl-own-gold"]["orders"].parents == ("pl-silver",)


def test_a_paused_pipeline_and_what_only_it_feeds_are_left_out() -> None:
    silver = first_pipeline("pl-silver", status="paused")
    gold = pipeline("pl-gold", target="gold.orders_daily", inputs=[("silver", "orders_clean")])

    assert graph_for(silver, gold) == {}


def test_a_target_lag_pipeline_is_left_out() -> None:
    silver = first_pipeline("pl-silver", target_lag={"kind": "lag", "minutes": 5})
    gold = pipeline("pl-gold", target="gold.orders_daily", inputs=[("silver", "orders_clean")])

    assert graph_for(silver, gold) == {}


def test_a_cycle_is_left_out() -> None:
    first = first_pipeline("pl-first")
    a = pipeline("pl-a", target="silver.a", inputs=[("bronze", "orders"), ("gold", "b")])
    b = pipeline("pl-b", target="gold.b", inputs=[("silver", "a")])
    tail = pipeline("pl-tail", target="gold.tail", inputs=[("gold", "b")])

    graph = graph_for(first, a, b, tail)

    assert "pl-a" not in graph
    assert "pl-b" not in graph
    assert "pl-tail" not in graph


def test_with_the_switch_off_nothing_below_the_first_pipeline_is_in_the_chain() -> None:
    silver = first_pipeline("pl-silver", depends_on=[])
    gold = pipeline("pl-gold", target="gold.orders_daily", inputs=[("silver", "orders_clean")])

    assert graph_for(silver, gold) == {}


def test_a_first_pipeline_that_also_reads_another_first_pipeline_has_parents() -> None:
    first = first_pipeline("pl-first")
    second = first_pipeline("pl-second", target="silver.second", inputs=None)
    second["definition"]["inputs"] = [
        {"zone": "bronze", "table": "orders"},
        {"zone": "silver", "table": "orders_clean"},
    ]

    graph = graph_for(first, second)

    assert graph["pl-second"]["orders"].parents == ("pl-first",)
    assert graph["pl-second"]["orders"].ancestors == ("pl-first",)


# ── BLD-14 T7: the polling sensor ──────────────────────────────────────────

import json
import time
from types import SimpleNamespace
from typing import Any
from unittest.mock import patch

from dagster import DagsterRunStatus, RunRequest, SkipReason, job

from dispar_orchestrate.authored_factory import AuthoredPipelineConfig
from dispar_orchestrate.reupload_chain import (
    AUTHORED_CHAIN_SENSOR_NAME,
    CHAIN_TRIGGER_VALUE,
    CHAIN_WAIT_LIMIT_SECONDS,
    REUPLOAD_ROOT_TAG,
    REUPLOAD_TABLE_TAG,
    Lookups,
    Root,
    RunInfo,
    build_authored_chain_sensor,
    decide,
)


def lookups(
    pipeline_id: str,
    runs: dict[tuple[str, str], RunInfo] | None = None,
    *,
    newer: bool = False,
    in_flight: bool = False,
) -> Lookups:
    runs = runs or {}
    return Lookups(
        pipeline_id=pipeline_id,
        run_for_tag=lambda pid, root: runs.get((pid, root)),
        newer_root=lambda table, root: newer,
        in_flight=lambda pid: in_flight,
    )


ROOT = Root(run_id="root-1", table="orders", end_time=1_000.0)
NOW = 1_000.0 + 60.0


def test_a_pipeline_starts_when_every_parent_succeeded_for_this_reupload() -> None:
    entry = ChainEntry(parents=("pl-silver",), ancestors=("pl-silver",))
    runs = {("pl-silver", "root-1"): RunInfo("silver-run", "SUCCESS")}

    decision = decide(ROOT, entry, lookups("pl-gold", runs), NOW)

    assert decision.action == "run"
    assert decision.run_key == "reupload-chain:root-1:pl-gold"
    assert decision.tags == {REUPLOAD_ROOT_TAG: "root-1", REUPLOAD_TABLE_TAG: "orders"}


def test_a_pipeline_waits_while_one_branch_of_a_diamond_is_running() -> None:
    entry = ChainEntry(
        parents=("pl-left", "pl-right"), ancestors=("pl-first", "pl-left", "pl-right")
    )
    runs = {
        ("pl-left", "root-1"): RunInfo("left-run", "SUCCESS"),
        ("pl-right", "root-1"): RunInfo("right-run", "STARTED", in_flight=True),
    }

    decision = decide(ROOT, entry, lookups("pl-join", runs), NOW)

    assert decision.action == "wait"
    assert decision.run_key is None


def test_a_failed_parent_stops_the_chain_and_records_the_cause() -> None:
    entry = ChainEntry(parents=("pl-silver",), ancestors=("pl-silver",))
    runs = {("pl-silver", "root-1"): RunInfo("silver-run", "FAILURE")}

    decision = decide(ROOT, entry, lookups("pl-gold", runs), NOW)

    assert decision.action == "record"
    assert (decision.outcome, decision.reason, decision.cause) == (
        "not_run",
        "upstream_failed",
        "pl-silver",
    )


def test_a_failure_two_steps_up_is_named_as_the_cause() -> None:
    entry = ChainEntry(
        parents=("pl-silver",), ancestors=("pl-first", "pl-silver")
    )
    runs = {
        ("pl-first", "root-1"): RunInfo("first-run", "FAILURE"),
        ("pl-silver", "root-1"): RunInfo("silver-run", "SUCCESS"),
    }

    decision = decide(ROOT, entry, lookups("pl-gold", runs), NOW)

    assert (decision.reason, decision.cause) == ("upstream_failed", "pl-first")


def test_a_cancelled_parent_records_upstream_cancelled() -> None:
    entry = ChainEntry(parents=("pl-silver",), ancestors=("pl-silver",))
    runs = {("pl-silver", "root-1"): RunInfo("silver-run", "CANCELED")}

    decision = decide(ROOT, entry, lookups("pl-gold", runs), NOW)

    assert (decision.outcome, decision.reason, decision.cause) == (
        "not_run",
        "upstream_cancelled",
        "pl-silver",
    )


def test_the_run_key_is_the_same_for_the_same_reupload_so_it_runs_once() -> None:
    entry = ChainEntry(parents=("pl-silver",), ancestors=("pl-silver",))
    runs = {("pl-silver", "root-1"): RunInfo("silver-run", "SUCCESS")}
    answer = lookups("pl-gold", runs)

    first = decide(ROOT, entry, answer, NOW)
    second = decide(ROOT, entry, answer, NOW + 1)

    assert first.run_key == second.run_key == "reupload-chain:root-1:pl-gold"


def test_a_newer_reupload_supersedes_an_older_one_that_has_not_launched() -> None:
    entry = ChainEntry(parents=("pl-silver",), ancestors=("pl-silver",))

    decision = decide(ROOT, entry, lookups("pl-gold", newer=True), NOW)

    assert decision.action == "record"
    assert decision.outcome == "superseded"


def test_a_pipeline_with_a_run_in_flight_is_not_launched_again() -> None:
    entry = ChainEntry(parents=("pl-silver",), ancestors=("pl-silver",))
    runs = {("pl-silver", "root-1"): RunInfo("silver-run", "SUCCESS")}

    decision = decide(ROOT, entry, lookups("pl-gold", runs, in_flight=True), NOW)

    assert decision.action == "wait"


def test_waiting_past_six_hours_records_wait_expired() -> None:
    entry = ChainEntry(parents=("pl-silver", "pl-other"), ancestors=("pl-silver", "pl-other"))

    decision = decide(
        ROOT,
        entry,
        lookups("pl-gold"),
        ROOT.end_time + CHAIN_WAIT_LIMIT_SECONDS + 1,
    )

    assert (decision.outcome, decision.reason, decision.cause) == (
        "not_run",
        "wait_expired",
        "pl-silver",
    )


def test_a_settled_newer_reupload_supersedes_an_older_open_one() -> None:
    """BLD-14 review R4: R2 was settled on an earlier tick and is no longer
    in the open set, but it is still a newer re-upload of the same table.
    R1 must be superseded, not launched."""
    base = time.time() - 400
    roots = [
        _root_record("R2", "orders", base + 200),
        _root_record("R1", "orders", base),
    ]
    parent = SimpleNamespace(
        run_id="silver-r1",
        job_name="authored__pl_silver",
        status=DagsterRunStatus.SUCCESS,
        tags={REUPLOAD_ROOT_TAG: "R1", REUPLOAD_TABLE_TAG: "orders"},
    )
    instance = _StubInstance(roots, [SimpleNamespace(dagster_run=parent, end_time=base)])
    context = _StubContext(
        json.dumps({"floor": 0, "settled": {"pl-gold": ["R2"]}}), instance
    )
    silver = first_pipeline("pl-silver", "orders", target="silver.orders_clean")
    gold = pipeline("pl-gold", target="serving.orders_daily", inputs=[("silver", "orders_clean")])

    @job(name="authored__pl_gold")
    def gold_job() -> None:
        return None

    sensor = build_authored_chain_sensor(
        [gold_job],
        AuthoredPipelineConfig(api_url="http://api.invalid", run_token="token"),
    )

    with (
        patch("dispar_orchestrate.reupload_chain._fetch_runnable_triggers", return_value=[silver, gold]),
        patch("dispar_orchestrate.reupload_chain._post_chain_step", return_value=True) as post,
        patch("dispar_orchestrate.reupload_chain._post_trigger_checks", return_value=True),
    ):
        out = list(sensor._raw_fn(context))

    assert not [item for item in out if isinstance(item, RunRequest)], (
        f"an older open re-upload must not launch: {out}"
    )
    bodies = [call.args[2] for call in post.call_args_list]
    assert any(
        b.get("rootRunId") == "R1" and b.get("outcome") == "superseded" for b in bodies
    ), f"the older root must be superseded: {bodies}"


def test_a_second_reupload_waits_for_the_next_tick_after_one_launch() -> None:
    """BLD-14 review R3: the instance does not yet hold a request yielded
    earlier in this tick, so `in_flight` cannot stop a second launch for
    another root. At most one run per pipeline per tick; the older root
    waits (and is superseded on a later tick)."""
    base = time.time() - 400
    # Equal end times: neither root supersedes the other (R4 is a separate
    # finding), so both would launch unless R3 limits the tick.
    roots = [
        _root_record("R2", "orders", base + 200),
        _root_record("R1", "orders", base + 200),
    ]

    def parent(root_id: str):
        run = SimpleNamespace(
            run_id=f"silver-{root_id}",
            job_name="authored__pl_silver",
            status=DagsterRunStatus.SUCCESS,
            tags={REUPLOAD_ROOT_TAG: root_id, REUPLOAD_TABLE_TAG: "orders"},
        )
        return SimpleNamespace(dagster_run=run, end_time=base + 200)

    instance = _StubInstance(roots, [parent("R1"), parent("R2")])
    context = _StubContext('{"floor": 0, "settled": {}}', instance)
    silver = first_pipeline("pl-silver", "orders", target="silver.orders_clean")
    gold = pipeline("pl-gold", target="serving.orders_daily", inputs=[("silver", "orders_clean")])

    @job(name="authored__pl_gold")
    def gold_job() -> None:
        return None

    sensor = build_authored_chain_sensor(
        [gold_job],
        AuthoredPipelineConfig(api_url="http://api.invalid", run_token="token"),
    )

    with (
        patch("dispar_orchestrate.reupload_chain._fetch_runnable_triggers", return_value=[silver, gold]),
        patch("dispar_orchestrate.reupload_chain._post_chain_step", return_value=True),
        patch("dispar_orchestrate.reupload_chain._post_trigger_checks", return_value=True),
    ):
        out = list(sensor._raw_fn(context))
    requests = [item for item in out if isinstance(item, RunRequest)]
    assert len(requests) == 1, f"one run per pipeline per tick: {out}"
    assert requests[0].run_key == "reupload-chain:R2:pl-gold"


def test_two_reuploads_with_the_newer_load_queued_start_gold_once_for_r2() -> None:
    """BLD-14 review R2 + BLD-24 D4b: R2 ends while R1's first-pipeline run is
    still queued. The consolidated `authored_chain_sensor` owns the first
    pipeline's launch too (`authored_dependency_sensor` steps aside for the
    file load). While R1 is queued, P4 keeps pl-first from overlapping; once
    R1 finishes, `authored_chain_sensor` launches R2's own tagged run, and
    Gold then supersedes R1 and runs once for R2 with no false wait_expired."""
    base = time.time() - 400
    roots = [
        _root_record("R2", "orders", base + 200),
        _root_record("R1", "orders", base),
    ]

    def tagged(run_id: str, root_id: str, status: DagsterRunStatus, job_name: str = "authored__pl_first"):
        run = SimpleNamespace(
            run_id=run_id,
            job_name=job_name,
            status=status,
            tags={REUPLOAD_ROOT_TAG: root_id, REUPLOAD_TABLE_TAG: "orders"},
        )
        return SimpleNamespace(dagster_run=run, end_time=base + 200, start_time=base + 190)

    @job(name="authored__pl_first")
    def first_job() -> None:
        return None

    @job(name="authored__pl_gold")
    def gold_job() -> None:
        return None

    first = first_pipeline("pl-first")
    gold = pipeline("pl-gold", target="gold.orders_daily", inputs=[("silver", "orders_clean")])
    triggers = [first, gold]
    cfg = AuthoredPipelineConfig(api_url="http://api.invalid", run_token="token")

    # Consolidated `authored_dependency_sensor` must step aside for the file load.
    dep_sensor = build_authored_dependency_sensor([first_job, gold_job], cfg)
    with (
        patch("dispar_orchestrate.authored_factory._fetch_runnable_triggers", return_value=triggers),
        patch("dispar_orchestrate.authored_factory._post_trigger_checks", return_value=True),
    ):
        dep_out = list(
            dep_sensor._raw_fn(
                _StubContext('{"floor": 0}', _StubInstance(roots))
            )
        )
    assert len(dep_out) == 1 and isinstance(dep_out[0], SkipReason), (
        f"the chain owns the first pipeline's file-load launch: {dep_out}"
    )
    assert "BLD-14" in dep_out[0].skip_message

    chain_sensor = build_authored_chain_sensor([first_job, gold_job], cfg)

    # Tick 1: while R1's first run is still QUEUED, P4 prevents overlapping pl-first.
    queued_instance = _StubInstance(roots, [tagged("first-r1", "R1", DagsterRunStatus.QUEUED)])
    with (
        patch("dispar_orchestrate.reupload_chain._fetch_runnable_triggers", return_value=triggers),
        patch("dispar_orchestrate.reupload_chain._post_chain_step", return_value=True),
        patch("dispar_orchestrate.reupload_chain._post_trigger_checks", return_value=True),
    ):
        queued_out = list(
            chain_sensor._raw_fn(
                _StubContext('{"floor": 0, "settled": {}}', queued_instance)
            )
        )
    assert not [item for item in queued_out if isinstance(item, RunRequest)], (
        f"P4 must not launch pl-first while first-r1 is still queued: {queued_out}"
    )

    # Tick 2: once R1 finishes, `authored_chain_sensor` launches R2's own first run.
    ready_instance = _StubInstance(roots, [tagged("first-r1", "R1", DagsterRunStatus.SUCCESS)])
    with (
        patch("dispar_orchestrate.reupload_chain._fetch_runnable_triggers", return_value=triggers),
        patch("dispar_orchestrate.reupload_chain._post_chain_step", return_value=True),
        patch("dispar_orchestrate.reupload_chain._post_trigger_checks", return_value=True),
    ):
        first_out = list(
            chain_sensor._raw_fn(
                _StubContext('{"floor": 0, "settled": {}}', ready_instance)
            )
        )
    first_requests = [item for item in first_out if isinstance(item, RunRequest)]
    assert any(
        r.job_name == "authored__pl_first"
        and r.tags
        and r.tags.get(REUPLOAD_ROOT_TAG) == "R2"
        and r.tags.get(TRIGGER_TAG) == CHAIN_TRIGGER_VALUE
        for r in first_requests
    ), f"the chain must launch R2's first run itself: {first_out}"

    # Tick 3: once R2's first run succeeds, Gold runs once for R2 and supersedes R1.
    gold_instance = _StubInstance(
        roots,
        [
            tagged("first-r1", "R1", DagsterRunStatus.SUCCESS),
            tagged("first-r2", "R2", DagsterRunStatus.SUCCESS),
        ],
    )
    gold_context = _StubContext('{"floor": 0, "settled": {}}', gold_instance)
    with (
        patch("dispar_orchestrate.reupload_chain._fetch_runnable_triggers", return_value=triggers),
        patch("dispar_orchestrate.reupload_chain._post_chain_step", return_value=True) as post,
        patch("dispar_orchestrate.reupload_chain._post_trigger_checks", return_value=True),
    ):
        out = list(chain_sensor._raw_fn(gold_context))

    gold_requests = [
        item for item in out if isinstance(item, RunRequest) and item.job_name == "authored__pl_gold"
    ]
    assert len(gold_requests) == 1, f"Gold must run once, for R2: {out}"
    assert gold_requests[0].run_key == "reupload-chain:R2:pl-gold"
    assert gold_requests[0].tags is not None
    assert gold_requests[0].tags.get(TRIGGER_TAG) == CHAIN_TRIGGER_VALUE
    bodies = [call.args[2] for call in post.call_args_list]
    assert any(
        b.get("rootRunId") == "R1" and b.get("outcome") == "superseded" for b in bodies
    ), f"R1 must be superseded: {bodies}"
    assert not any(b.get("reason") == "wait_expired" for b in bodies), (
        f"no false expiry while R2 loaded the table: {bodies}"
    )


def test_a_tick_that_launches_a_run_yields_no_skip_reason() -> None:
    """BLD-14 G9: Dagster refuses a tick that yields both a RunRequest and
    a SkipReason (CheckError on the chain sensor). With one root ready and
    another still waiting, this tick must yield ONLY RunRequests; the
    waiting root's explanation goes to the log, not to a SkipReason."""
    base = time.time() - 400
    roots = [
        _root_record("R-ready", "orders", base + 200),
        _root_record("R-wait", "other", base + 100),
    ]
    parent = SimpleNamespace(
        run_id="silver-ready",
        job_name="authored__pl_silver",
        status=DagsterRunStatus.SUCCESS,
        tags={REUPLOAD_ROOT_TAG: "R-ready", REUPLOAD_TABLE_TAG: "orders"},
    )
    instance = _StubInstance(roots, [SimpleNamespace(dagster_run=parent, end_time=base + 200)])
    context = _StubContext('{"floor": 0, "settled": {}}', instance)
    silver = first_pipeline("pl-silver", "orders", target="silver.orders_clean")
    other_parent = first_pipeline("pl-other-parent", "other", target="silver.other_clean")
    gold = pipeline(
        "pl-gold",
        target="serving.orders_daily",
        inputs=[("silver", "orders_clean"), ("silver", "other_clean")],
    )
    triggers = [silver, other_parent, gold]

    @job(name="authored__pl_gold")
    def gold_job() -> None:
        return None

    sensor = build_authored_chain_sensor(
        [gold_job],
        AuthoredPipelineConfig(api_url="http://api.invalid", run_token="token"),
    )
    with (
        patch("dispar_orchestrate.reupload_chain._fetch_runnable_triggers", return_value=triggers),
        patch("dispar_orchestrate.reupload_chain._post_chain_step", return_value=True),
        patch("dispar_orchestrate.reupload_chain._post_trigger_checks", return_value=True),
    ):
        out = list(sensor._raw_fn(context))

    assert len(out) == 1, f"only the launched run may be yielded: {out}"
    assert isinstance(out[0], RunRequest), f"a launching tick yields no SkipReason: {out}"
    assert out[0].job_name == "authored__pl_gold"
    assert out[0].tags is not None and out[0].tags[TRIGGER_TAG] == CHAIN_TRIGGER_VALUE


def test_a_reupload_is_not_lost_behind_twenty_one_loads_of_other_tables() -> None:
    """BLD-14 review R1: a chain waits up to six hours. Twenty-one loads of
    other tables after the re-upload must not push it out of the sensor's
    view and leave it lost with no record. The target load is the OLDEST
    root here, so a recency-capped scan drops it and the test fails."""
    base = time.time() - 200
    roots = [_root_record(f"other-{i}", "other", base + i) for i in range(21)]
    roots.append(_root_record("root-target", "orders", base - 100))
    parent = SimpleNamespace(
        run_id="silver-run",
        job_name="authored__pl_silver",
        status=DagsterRunStatus.SUCCESS,
        tags={REUPLOAD_ROOT_TAG: "root-target", REUPLOAD_TABLE_TAG: "orders"},
    )
    instance = _StubInstance(
        roots,
        [SimpleNamespace(dagster_run=parent, end_time=NOW)],
    )
    context = _StubContext('{"floor": 0, "settled": {}}', instance)
    silver = first_pipeline("pl-silver", "orders", target="silver.orders_clean")
    gold = pipeline("pl-gold", target="serving.orders_daily", inputs=[("silver", "orders_clean")])

    @job(name="authored__pl_gold")
    def gold_job() -> None:
        return None

    sensor = build_authored_chain_sensor(
        [gold_job],
        AuthoredPipelineConfig(api_url="http://api.invalid", run_token="token"),
    )
    with (
        patch("dispar_orchestrate.reupload_chain._fetch_runnable_triggers", return_value=[silver, gold]),
        patch("dispar_orchestrate.reupload_chain._post_chain_step", return_value=True),
        patch("dispar_orchestrate.reupload_chain._post_trigger_checks", return_value=True),
    ):
        out = list(sensor._raw_fn(context))

    requests_out = [item for item in out if isinstance(item, RunRequest)]
    assert len(requests_out) == 1, f"the re-upload must still start Gold: {out}"
    assert requests_out[0].run_key == "reupload-chain:root-target:pl-gold"
    assert requests_out[0].job_name == "authored__pl_gold"


def _root_record(run_id: str, table: str, end_time: float) -> SimpleNamespace:
    run = SimpleNamespace(
        run_id=run_id,
        job_name="file_ingest_job",
        status=DagsterRunStatus.SUCCESS,
        tags={},
        run_config={
            "ops": {"ingest_uploaded_file": {"config": {"bronze_table_name": table}}}
        },
    )
    return SimpleNamespace(dagster_run=run, end_time=end_time, start_time=end_time - 10)


class _StubInstance:
    def __init__(self, roots: list, tagged: list | None = None) -> None:
        self.roots = roots
        self.tagged = tagged or []
        self.calls: list[Any] = []

    def get_run_records(self, filters, limit=None):
        self.calls.append((filters, limit))
        if filters.tags and filters.tags.get(REUPLOAD_ROOT_TAG):
            root_id = filters.tags[REUPLOAD_ROOT_TAG]
            matched = [
                record
                for record in self.tagged
                if (filters.job_name is None or record.dagster_run.job_name == filters.job_name)
                and (getattr(record.dagster_run, "tags", None) or {}).get(REUPLOAD_ROOT_TAG) == root_id
            ]
            return matched[:limit] if limit else matched
        if filters.job_name == "file_ingest_job":
            roots = self.roots
            if getattr(filters, "updated_after", None) is not None:
                cutoff = filters.updated_after.timestamp()
                roots = [r for r in roots if (r.end_time or 0.0) >= cutoff]
            return roots[:limit] if limit else roots
        if filters.job_name is None:
            records = list(self.roots) + list(self.tagged)
            if filters.statuses:
                statuses = set(filters.statuses)
                records = [r for r in records if r.dagster_run.status in statuses]
            if getattr(filters, "updated_after", None) is not None:
                cutoff = filters.updated_after.timestamp()
                records = [r for r in records if (r.end_time or 0.0) >= cutoff]
            return records[:limit] if limit else records
        records = [r for r in self.tagged if r.dagster_run.job_name == filters.job_name]
        if filters.statuses:
            statuses = set(filters.statuses)
            records = [r for r in records if r.dagster_run.status in statuses]
        return records[:limit] if limit else records


class _StubContext:
    def __init__(self, cursor: str | None, instance: _StubInstance, dagster_run: Any = None) -> None:
        self.cursor = cursor
        self.instance = instance
        self.dagster_run = dagster_run
        self.updated: list[str] = []

    def update_cursor(self, value: str) -> None:
        self.updated.append(value)
        self.cursor = value


def _gold_chain_fixtures() -> tuple[list[dict], Any]:
    silver = first_pipeline("pl-silver", "orders", target="silver.orders_clean")
    gold = pipeline("pl-gold", target="serving.orders_daily", inputs=[("silver", "orders_clean")])

    @job(name="authored__pl_gold")
    def _placeholder_job() -> None:
        return None

    return [silver, gold], _placeholder_job


def test_the_first_tick_sets_the_floor_and_launches_nothing() -> None:
    triggers, gold_job = _gold_chain_fixtures()
    instance = _StubInstance([_root_record("root-1", "orders", NOW)])
    context = _StubContext(None, instance)
    sensor = build_authored_chain_sensor(
        [gold_job], AuthoredPipelineConfig(api_url="http://api.invalid", run_token="token")
    )
    with (
        patch("dispar_orchestrate.reupload_chain._fetch_runnable_triggers", return_value=triggers),
        patch("dispar_orchestrate.reupload_chain._post_trigger_checks", return_value=True) as post_checks,
    ):
        out = list(sensor._raw_fn(context))

    assert len(out) == 1
    assert isinstance(out[0], SkipReason)
    assert "floor" in out[0].skip_message
    cursor = json.loads(context.updated[-1])
    assert cursor["settled"] == {}
    assert cursor["floor"] > 0
    assert post_checks.call_count == 1
    posted = post_checks.call_args.args[1]
    assert {c["pipelineId"] for c in posted} == {"pl-silver", "pl-gold"}
    assert all(c["sensorKind"] == "chain" and c["status"] == "SKIPPED" for c in posted)


def test_a_root_is_settled_only_after_its_record_was_accepted() -> None:
    triggers, gold_job = _gold_chain_fixtures()
    tagged_run = SimpleNamespace(
        run_id="gold-run",
        job_name="authored__pl_gold",
        status=DagsterRunStatus.SUCCESS,
        tags={REUPLOAD_ROOT_TAG: "root-1", REUPLOAD_TABLE_TAG: "orders"},
    )
    ended = time.time() - 10
    tagged = [SimpleNamespace(dagster_run=tagged_run, end_time=ended)]
    instance = _StubInstance([_root_record("root-1", "orders", ended)], tagged)
    sensor = build_authored_chain_sensor(
        [gold_job], AuthoredPipelineConfig(api_url="http://api.invalid", run_token="token")
    )

    context = _StubContext('{"floor": 0, "settled": {}}', instance)
    with (
        patch("dispar_orchestrate.reupload_chain._fetch_runnable_triggers", return_value=triggers),
        patch("dispar_orchestrate.reupload_chain._post_chain_step", return_value=False),
        patch("dispar_orchestrate.reupload_chain._post_trigger_checks", return_value=True),
    ):
        list(sensor._raw_fn(context))
    cursor = json.loads(context.updated[-1])
    assert cursor["settled"].get("pl-gold", []) == [], "a refused post must be retried next tick"

    context2 = _StubContext('{"floor": 0, "settled": {}}', instance)
    with (
        patch("dispar_orchestrate.reupload_chain._fetch_runnable_triggers", return_value=triggers),
        patch("dispar_orchestrate.reupload_chain._post_chain_step", return_value=True) as post,
        patch("dispar_orchestrate.reupload_chain._post_trigger_checks", return_value=True),
    ):
        list(sensor._raw_fn(context2))
    assert post.call_count == 1
    cursor2 = json.loads(context2.updated[-1])
    assert cursor2["settled"]["pl-gold"] == ["root-1"]


def test_consolidated_chain_sensor_name_interval_and_default_status() -> None:
    sensor = build_authored_chain_sensor(
        [], AuthoredPipelineConfig(api_url="http://api.invalid", run_token="token")
    )
    assert sensor.name == AUTHORED_CHAIN_SENSOR_NAME == "authored_chain_sensor"
    assert sensor.minimum_interval_seconds == 30
    assert sensor.default_status.name == "RUNNING"


def test_no_token_skips_chain_tick_without_http_calls() -> None:
    cfg = AuthoredPipelineConfig(api_url="http://api.invalid", run_token="")
    sensor = build_authored_chain_sensor([], cfg)
    ctx = _StubContext(None, _StubInstance([]))
    with patch("dispar_orchestrate.reupload_chain._fetch_runnable_triggers") as fetch:
        out = list(sensor._raw_fn(ctx))
    assert fetch.call_count == 0
    assert len(out) == 1 and isinstance(out[0], SkipReason)
    assert "PIPELINE_RUN_TOKEN" in out[0].skip_message


def test_chain_sensor_rejects_unlisted_job_name_outside_allowlist() -> None:
    """BLD-2 R1 BLOCKER 2 + BLD-24 D4b: a pipeline returned by
    `/api/pipelines/runnable/triggers` whose job is NOT in the loaded
    `allowed_jobs` allowlist must NEVER emit a `RunRequest`."""
    silver = first_pipeline("pl-silver", "orders", target="silver.orders_clean")
    rogue = pipeline("pl-rogue-not-loaded", target="serving.rogue", inputs=[("silver", "orders_clean")])
    base = time.time() - 100
    roots = [_root_record("R-1", "orders", base)]
    silver_ok = SimpleNamespace(
        dagster_run=SimpleNamespace(
            run_id="silver-ok",
            job_name="authored__pl_silver",
            status=DagsterRunStatus.SUCCESS,
            tags={REUPLOAD_ROOT_TAG: "R-1", REUPLOAD_TABLE_TAG: "orders"},
        ),
        end_time=base + 10,
    )
    sensor = build_authored_chain_sensor(
        [],  # empty allowlist: neither job is loaded
        AuthoredPipelineConfig(api_url="http://api.invalid", run_token="token"),
    )
    ctx = _StubContext('{"floor": 0, "settled": {}}', _StubInstance(roots, [silver_ok]))
    with (
        patch("dispar_orchestrate.reupload_chain._fetch_runnable_triggers", return_value=[silver, rogue]),
        patch("dispar_orchestrate.reupload_chain._post_chain_step", return_value=True),
        patch("dispar_orchestrate.reupload_chain._post_trigger_checks", return_value=True) as post_checks,
    ):
        out = list(sensor._raw_fn(ctx))

    assert not [item for item in out if isinstance(item, RunRequest)], out
    assert len(out) == 1 and isinstance(out[0], SkipReason)
    assert "allowlist" in out[0].skip_message
    posted = post_checks.call_args.args[1]
    rogue_checks = [c for c in posted if c["pipelineId"] == "pl-rogue-not-loaded"]
    assert len(rogue_checks) == 1 and rogue_checks[0]["status"] == "SKIPPED"


# ── BLD-26 (`LH-BLD-15-07`): downstream targetLag pipelines in the chain ──


def test_a_downstream_target_lag_gold_pipeline_participates_in_the_reupload_chain() -> None:
    """BLD-26 (`LH-BLD-15-07`) + BLD-24 D4b: a Bronze-reading starter with
    `targetLag` stays out of the chain (preserving BLD-2 D3/AC1), while a
    downstream Gold pipeline with `targetLag` DOES participate in its upstream
    Silver's re-upload chain under the single consolidated
    `authored_chain_sensor` (alongside `authored_lag_sensor`), runs after
    Silver succeeds, and records `not_run`/`upstream_failed` when Silver
    fails."""
    from dispar_orchestrate.authored_factory import (
        AUTHORED_LAG_SENSOR_NAME,
        build_authored_lag_sensor,
    )

    silver = first_pipeline("pl-silver", "orders", target="silver.orders_clean")
    gold = pipeline(
        "pl-gold",
        target="serving.orders_daily",
        inputs=[("silver", "orders_clean")],
        target_lag={"kind": "lag", "minutes": 5},
    )

    graph = graph_for(silver, gold)
    assert "pl-gold" in graph, graph
    assert graph["pl-gold"]["orders"] == ChainEntry(
        parents=("pl-silver",), ancestors=("pl-silver",)
    )

    @job(name="authored__pl_silver")
    def silver_job() -> None:
        return None

    @job(name="authored__pl_gold")
    def gold_job() -> None:
        return None

    cfg = AuthoredPipelineConfig(api_url="http://api.invalid", run_token="token")
    job_list = [silver_job, gold_job]

    chain_sensor = build_authored_chain_sensor(job_list, cfg)
    lag_sensor = build_authored_lag_sensor(job_list, cfg)
    assert chain_sensor.name == AUTHORED_CHAIN_SENSOR_NAME
    assert lag_sensor.name == AUTHORED_LAG_SENSOR_NAME
    assert "authored__pl_gold" in {j.name for j in chain_sensor.jobs}
    assert "authored__pl_gold" in {j.name for j in lag_sensor.jobs}

    # 1) Silver succeeds -> consolidated chain sensor launches Gold for R-ok.
    base = time.time() - 200
    roots = [_root_record("R-ok", "orders", base)]
    silver_ok = SimpleNamespace(
        dagster_run=SimpleNamespace(
            run_id="silver-ok-1",
            job_name="authored__pl_silver",
            status=DagsterRunStatus.SUCCESS,
            tags={REUPLOAD_ROOT_TAG: "R-ok", REUPLOAD_TABLE_TAG: "orders"},
        ),
        end_time=base + 10,
    )
    ok_ctx = _StubContext(
        '{"floor": 0, "settled": {"pl-silver": ["R-ok"]}}', _StubInstance(roots, [silver_ok])
    )
    with (
        patch("dispar_orchestrate.reupload_chain._fetch_runnable_triggers", return_value=[silver, gold]),
        patch("dispar_orchestrate.reupload_chain._post_chain_step", return_value=True) as post_ok,
        patch("dispar_orchestrate.reupload_chain._post_trigger_checks", return_value=True),
    ):
        ok_out = list(chain_sensor._raw_fn(ok_ctx))

    ok_reqs = [item for item in ok_out if isinstance(item, RunRequest)]
    assert len(ok_reqs) == 1, ok_out
    assert ok_reqs[0].job_name == "authored__pl_gold"
    assert ok_reqs[0].run_key == "reupload-chain:R-ok:pl-gold"
    assert ok_reqs[0].tags == {
        REUPLOAD_ROOT_TAG: "R-ok",
        REUPLOAD_TABLE_TAG: "orders",
        TRIGGER_TAG: CHAIN_TRIGGER_VALUE,
    }
    assert post_ok.call_count == 0, "started/succeeded is recorded once the run exists"

    # 2) Silver fails -> Gold does NOT launch and records not_run/upstream_failed.
    roots_fail = [_root_record("R-fail", "orders", base + 20)]
    silver_fail = SimpleNamespace(
        dagster_run=SimpleNamespace(
            run_id="silver-fail-1",
            job_name="authored__pl_silver",
            status=DagsterRunStatus.FAILURE,
            tags={REUPLOAD_ROOT_TAG: "R-fail", REUPLOAD_TABLE_TAG: "orders"},
        ),
        end_time=base + 30,
    )
    fail_ctx = _StubContext(
        '{"floor": 0, "settled": {"pl-silver": ["R-fail"]}}',
        _StubInstance(roots_fail, [silver_fail]),
    )
    with (
        patch("dispar_orchestrate.reupload_chain._fetch_runnable_triggers", return_value=[silver, gold]),
        patch("dispar_orchestrate.reupload_chain._post_chain_step", return_value=True) as post_fail,
        patch("dispar_orchestrate.reupload_chain._post_trigger_checks", return_value=True),
    ):
        fail_out = list(chain_sensor._raw_fn(fail_ctx))

    assert not [item for item in fail_out if isinstance(item, RunRequest)], fail_out
    bodies = [call.args[2] for call in post_fail.call_args_list]
    assert bodies == [
        {
            "rootRunId": "R-fail",
            "sourceTable": "bronze.orders",
            "outcome": "not_run",
            "reason": "upstream_failed",
            "runId": None,
            "causePipelineId": "pl-silver",
        }
    ], bodies


def test_a_three_hop_chain_flows_through_a_downstream_target_lag_pipeline() -> None:
    silver = first_pipeline("pl-silver", "orders", target="silver.orders_clean")
    mid = pipeline(
        "pl-mid",
        target="silver.orders_enriched",
        inputs=[("silver", "orders_clean")],
        target_lag={"kind": "lag", "minutes": 5},
    )
    gold = pipeline(
        "pl-gold",
        target="serving.orders_kpi",
        inputs=[("silver", "orders_enriched")],
    )

    graph = graph_for(silver, mid, gold)
    assert graph["pl-mid"]["orders"] == ChainEntry(
        parents=("pl-silver",), ancestors=("pl-silver",)
    )
    assert graph["pl-gold"]["orders"] == ChainEntry(
        parents=("pl-mid",), ancestors=("pl-mid", "pl-silver")
    )


def test_legacy_gold_and_serving_zones_match_in_the_reupload_chain() -> None:
    silver = first_pipeline("pl-silver", "orders", target="silver.orders_clean")
    gold_mid = pipeline(
        "pl-gold-mid",
        target="gold.orders_summary",
        inputs=[("silver", "orders_clean")],
        target_lag={"kind": "lag", "minutes": 5},
    )
    serving_final = pipeline(
        "pl-serving-final",
        target="serving.orders_final",
        inputs=[("serving", "orders_summary")],
    )

    graph = graph_for(silver, gold_mid, serving_final)
    assert graph["pl-serving-final"]["orders"] == ChainEntry(
        parents=("pl-gold-mid",), ancestors=("pl-gold-mid", "pl-silver")
    )

