"""Code-location entrypoint. Module path is `dispar_orchestrate.definitions`
because `lakehouse_api::config::Config::dagster_location`'s existing
default (since before P3 — ported from `src/services/clients/dagster.ts`)
already names it; see `docs/adr/0005-dagster-code-location-ownership-and-packaging.md`.

Using `Definitions` (not the legacy `@repository` decorator) means Dagster
auto-names the one repository this code location exposes `__repository__`
— the other half of `DAGSTER_REPO`'s existing default.
"""

from dagster import Definitions
from dispar_orchestrate.agent_runs import agent_run_job, agent_run_schedules
from dispar_orchestrate.alerts_run import alerts_run_job, alerts_run_schedule
from dispar_orchestrate.assets import bronze_ingest_job
from dispar_orchestrate.authored_factory import (
    authored_dependency_sensors,
    authored_jobs,
    authored_lag_sensor,
    authored_schedules,
)
from dispar_orchestrate.bronze_reconcile import (
    bronze_registry_reconcile_job,
    bronze_registry_reconcile_schedule,
    bronze_registry_reconcile_sensor,
)
from dispar_orchestrate.capacity_snapshot import (
    capacity_snapshot_job,
    capacity_snapshot_schedule,
)
from dispar_orchestrate.cdc_apply import cdc_apply_job, cdc_apply_sensor
from dispar_orchestrate.discover import discover_job
from dispar_orchestrate.file_ingest import file_ingest_job
from dispar_orchestrate.gold_export import (
    gold_export_job,
    gold_export_schedule,
)
from dispar_orchestrate.gold_latest_copy import gold_latest_copy_job
from dispar_orchestrate.iceberg_sync import (
    iceberg_sync_job,
    iceberg_sync_sensor,
)
from dispar_orchestrate.ingest_factory import ingest_job, ingest_schedule_sensor
from dispar_orchestrate.maintenance import (
    bronze_maintenance_job,
    bronze_maintenance_schedule,
)
from dispar_orchestrate.pipeline_events import (
    pipeline_run_failed_sensor,
    pipeline_run_finished_sensor,
)
from dispar_orchestrate.replication_metrics import (
    replication_slot_check_job,
    replication_slot_check_schedule,
)
from dispar_orchestrate.reupload_chain import reupload_chain_sensors
from dispar_orchestrate.run_queue_sensor import run_queue_near_limit_sensor
from dispar_orchestrate.storage_snapshot import (
    storage_snapshot_job,
    storage_snapshot_schedule,
)

# P4 adds `bronze_maintenance_job` (+ its daily schedule), P5 adds
# `replication_slot_check_job` (R5's slot-lag/WAL-retention metrics), ADR
# 0010 adds `gold_export_job` (the scheduled trigger for Gold export to
# Iceberg, itself implemented in Rust — see `gold_export.py`'s module doc),
# and the copilot-operations-handover plan's T3.3 adds `agent_run_job` +
# `agent_run_schedules` (one `ScheduleDefinition` per digital employee that
# has a `schedule_cron` set, built from `GET /api/agents/employees` at
# code-load time — see `agent_runs.py`'s module doc for the full design and
# why that HTTP call can never crash this code location), all to the SAME
# code location as P3's `bronze_ingest_job` — one code location, one
# package, per ADR 0005 ("A future P4 [and P5] ... adds modules under the
# same `dispar_orchestrate` package and the same image, not new top-level
# directories"). WS0 item 11 adds `alerts_run_job` + `alerts_run_schedule`:
# unlike `agent_run_schedules` (per-employee, zero entries when its token
# is unset), `alerts_run_schedule` is a SINGLE, always-registered schedule
# (alert rules are evaluated as one batch, not per-row) — see
# `alerts_run.py`'s module doc for the full design.
#
# `capacity_snapshot_job` (+ its daily schedule) adds P6's bucket-capacity
# measurement, into the SAME code location for the same ADR 0005 reason —
# see `capacity_snapshot.py`'s module doc for its own design and the
# schema-ownership split with `bronze_catalog.py`.
#
# `storage_snapshot_job` (+ its daily schedule) adds OPS-8 part C's
# per-layer storage measurement, into the SAME code location for the same
# ADR 0005 reason — see `storage_snapshot.py`'s module doc for its own
# design and the schema-ownership split with `bronze_catalog.py`.
#
# WS4 items E1/E3/E4 add `authored_jobs`: one real `authored__<id>` job per
# console-authored pipeline in status `ready` or `paused`, built from
# `GET /api/pipelines/runnable` at code-load time, and `authored_schedules`:
# one schedule per such pipeline whose authored schedule is a cron — see
# `authored_factory.py`'s module doc for the design, its degrade-honestly
# fetch, and the reload that picks up console edits.
#
# WS6 restores `gold_export_schedule` (daily 04:00,
# `default_status=RUNNING`, same convention as every schedule below — see
# `gold_export.py`'s module-level comment for why RUNNING and for the
# still-open `auth_gate` floor gap this change does not close). It remains
# also launchable on demand from the Dagster UI, same as before.
# `agent_run_job`'s own schedules are no longer permanently empty: with
# `AGENT_RUN_TOKEN` set (see `lakehouse-api::main::bootstrap_agent_run_service`
# and docs/CONFIGURATION.md), `agent_run_schedules` holds one entry
# per scheduled employee; with it unset, `agent_run_schedules` is `[]` and
# `agent_run_job` stays launchable on demand only, exactly like
# `gold_export_job`.
#
# `file_ingest_job` (DATA-9, ADR 0014, T7 of
# `docs/superpowers/plans/2026-10-02-upload-file.md`) loads a file a user
# uploaded into a raw table. It is launched only by
# `POST /api/uploads/{id}/ingest`, with a run config naming the file, so it
# has no schedule and no sensor: there is no such thing as "the" uploaded
# file to run it on.
#
# `iceberg_sync_job` (DATA-66) exports and trims ONE publication, given
# by its run config; the API's after-write route and the
# `iceberg_sync_sensor` launch it. It is deliberately NOT on
# `SERIAL_JOB_NAMES`: `dagster.yaml` limits `lakehouse/iceberg-sync-target`
# to one run per unique value, so two tables sync in parallel and two
# syncs of one table queue. See `iceberg_sync.py`'s module doc.
#
# `discover_job` (SRC-13, docs/superpowers/plans/2026-10-15-src-13-table-discovery.md)
# lists what a MongoDB, Kafka, SFTP or Oracle source holds, and previews the
# columns of one object (also a REST endpoint), for the console's table picker. It
# is launched only by `POST /api/connectors/{id}/discovery/{kind}` and posts its
# answer back to the API; it has no schedule and no sensor, and it never loads.
defs = Definitions(
    jobs=[
        bronze_ingest_job,
        bronze_maintenance_job,
        # DATA-68 (LH-GOV-6-04 / LH-EXTRA-14): self-healing reconciliation of
        # Lakekeeper bronze tables missing from ClickHouse bronze_meta.
        bronze_registry_reconcile_job,
        replication_slot_check_job,
        gold_export_job,
        # DATA-6 (D6): launched only by `routes::gold::export`, with one
        # publish's run config — no schedule, no sensor, same reason as
        # `file_ingest_job` above.
        gold_latest_copy_job,
        # DATA-66 (D6): one publication per run; launched by the API and
        # by `iceberg_sync_sensor`, never scheduled directly.
        iceberg_sync_job,
        agent_run_job,
        alerts_run_job,
        capacity_snapshot_job,
        storage_snapshot_job,
        ingest_job,
        # SRC-4 slice 2: writes a change-capture connector's topics to Bronze.
        cdc_apply_job,
        file_ingest_job,
        discover_job,
        *authored_jobs,
    ],
    schedules=[
        bronze_maintenance_schedule,
        # DATA-68: periodic backstop for Bronze catalog self-healing (RUNNING).
        bronze_registry_reconcile_schedule,
        replication_slot_check_schedule,
        alerts_run_schedule,
        *agent_run_schedules,
        capacity_snapshot_schedule,
        storage_snapshot_schedule,
        gold_export_schedule,
        *authored_schedules,
    ],
    sensors=[
        # `ingest_job`'s connector schedules: one sensor reading them from
        # lakehouse-api, so a schedule saved in the console needs no reload --
        # see `ingest_factory.py`'s "Schedules" section.
        ingest_schedule_sensor,
        # SRC-4 slice 2: starts cdc_apply_job for a connector with changes to apply.
        cdc_apply_sensor,
        pipeline_run_failed_sensor,
        pipeline_run_finished_sensor,
        # DATA-66 D8: the per-table watcher, every 15 seconds.
        iceberg_sync_sensor,
        # R3 plan 2a: one `run_status_sensor` per authored pipeline with
        # non-empty `depends_on`, named `authored__<safe_id>_after` (the
        # same name the API layer fetches ticks for via
        # `GET /api/pipelines/{id}/schedule-ticks`). Pipelines without
        # `depends_on` contribute no entry, so the sensor list is empty
        # until an author wires a chain. See `authored_factory.py`'s
        # module doc for the ALL-semantics and run_key = upstream run id
        # design choices.
        *authored_dependency_sensors,
        # BLD-14 D6: one polling chain sensor per pipeline the D3 graph
        # can reach, named authored__<id>_chain (the Rust pause/resume
        # toggle stops the same sensor). No token means the list is empty.
        *reupload_chain_sensors,
        # BLD-24 D4a (`LH-BLD-1-12`): one consolidated target-lag sensor for
        # all authored lag pipelines, polling `POST /api/pipelines/runnable/lag-checks`
        # every 30 seconds instead of N per-pipeline `_lag` sensors.
        authored_lag_sensor,
        # OPS-37: warns when the run queue stays one below its limit for
        # fifteen minutes. It starts no run — the warning is the skipped
        # tick's reason — see `run_queue_sensor.py`'s module doc for why
        # the console's System status page cannot show it instead.
        run_queue_near_limit_sensor,
        # DATA-68: startup and 60s sensor that launches
        # `bronze_registry_reconcile_job` when Lakekeeper holds Bronze tables
        # missing from `lake.bronze_meta.dataset_catalog` (RUNNING).
        bronze_registry_reconcile_sensor,
    ],
)
