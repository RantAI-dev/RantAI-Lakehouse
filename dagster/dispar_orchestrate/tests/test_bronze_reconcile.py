"""Unit tests for `bronze_reconcile.py` (DATA-68, LH-GOV-6-04 / LH-EXTRA-14).

Verifies self-healing Bronze catalog reconciliation without touching any live
Lakekeeper, ClickHouse, or OIDC service: every HTTP call and ClickHouse query
is mocked in-process.
"""

from __future__ import annotations

import os
import unittest
from typing import Any
from unittest.mock import MagicMock, patch

import requests
from dagster import (
    DefaultScheduleStatus,
    DefaultSensorStatus,
    Failure,
    RunRequest,
    SkipReason,
    build_op_context,
    build_sensor_context,
)

# Clear import-time API tokens so importing `definitions` never touches the network.
os.environ.pop("AGENT_RUN_TOKEN", None)
os.environ.pop("PIPELINE_RUN_TOKEN", None)

from dispar_orchestrate import bronze_reconcile
from dispar_orchestrate.bronze_catalog import (
    ClickHouseTarget,
    SchemaDriftError,
    SlugConflictError,
)
from dispar_orchestrate.bronze_reconcile import (
    BronzeReconcileConfig,
    RECONCILE_AUTHOR,
    RECONCILE_JOB_NAME,
    SKIP_REASON_INVALID_IDENTIFIER,
    SKIP_REASON_METADATA_UNREADABLE,
    SKIP_REASON_REGISTRATION_FAILED,
    SKIP_REASON_SECONDARY_SLUG,
    evaluate_reconcile_sensor,
    reconcile_bronze_registry,
)
from dispar_orchestrate.connector_catalog import register_loaded_table
from dispar_orchestrate.definitions import defs


def _make_config(
    *,
    ch_oauth_client_id: str = "clickhouse-reader",
    ch_oauth_server_uri: str = "http://oidc.invalid/token",
    lakekeeper_token: str = "",
    check_secondary_registry: bool = True,
) -> BronzeReconcileConfig:
    return BronzeReconcileConfig(
        ch=ClickHouseTarget(
            url="http://clickhouse.invalid:8123",
            user="default",
            password="",
        ),
        lakekeeper_catalog_uri="http://lakekeeper.invalid/catalog",
        lakekeeper_warehouse="default",
        ch_oauth_client_id=ch_oauth_client_id,
        ch_oauth_server_uri=ch_oauth_server_uri,
        lakekeeper_token=lakekeeper_token,
        namespace="bronze",
        http_timeout_seconds=10,
        check_secondary_registry=check_secondary_registry,
    )


def _json_response(payload: Any, status_code: int = 200) -> MagicMock:
    resp = MagicMock()
    resp.status_code = status_code
    resp.json.return_value = payload
    resp.text = str(payload)
    if status_code >= 400:
        err = requests.HTTPError(f"HTTP {status_code}", response=resp)
        resp.raise_for_status.side_effect = err
    else:
        resp.raise_for_status.return_value = None
    return resp


def _table_metadata_doc(fields: list[dict[str, Any]]) -> dict[str, Any]:
    return {
        "metadata-location": "s3://warehouse/bronze/metadata/00001.json",
        "metadata": {
            "format-version": 2,
            "current-schema-id": 1,
            "schemas": [
                {"schema-id": 0, "type": "struct", "fields": []},
                {"schema-id": 1, "type": "struct", "fields": fields},
            ],
        },
    }


def _mock_lakekeeper_get(
    tables: list[str],
    metadata_by_table: dict[str, Any] | None = None,
    *,
    prefix: str = "wh-01",
):
    """Build a side_effect for `requests.get` serving Lakekeeper REST calls."""
    metadata_by_table = metadata_by_table or {}

    def _get(url: str, **kwargs: Any) -> MagicMock:
        if url.endswith("/v1/config"):
            return _json_response({"defaults": {"prefix": prefix}})
        if url.endswith(f"/v1/{prefix}/namespaces/bronze/tables"):
            return _json_response(
                {
                    "identifiers": [
                        {"namespace": ["bronze"], "name": name} for name in tables
                    ]
                }
            )
        marker = f"/v1/{prefix}/namespaces/bronze/tables/"
        if marker in url:
            table_name = url.split(marker, 1)[1]
            entry = metadata_by_table.get(table_name)
            if isinstance(entry, Exception):
                raise entry
            if isinstance(entry, MagicMock):
                return entry
            if entry is not None:
                return _json_response(entry)
            return _json_response({"error": "not found"}, status_code=404)
        raise AssertionError(f"unexpected GET URL: {url}")

    return _get


def _mock_ch_query_json(
    primary_rows: list[dict[str, str]],
    secondary_rows: list[dict[str, str]] | None = None,
):
    secondary_rows = secondary_rows or []

    def _query(self: ClickHouseTarget, statement: str) -> list[dict[str, str]]:
        if "bronze_meta_sec.dataset_catalog" in statement:
            return list(secondary_rows)
        if "bronze_meta.dataset_catalog" in statement:
            return list(primary_rows)
        raise AssertionError(f"unexpected ClickHouse query: {statement}")

    return _query


class BronzeReconcileTest(unittest.TestCase):
    def test_missing_lakekeeper_table_is_registered_via_register_loaded_table_with_expected_columns_and_slug(
        self,
    ) -> None:
        cfg = _make_config()
        metadata = {
            "orders_2026": _table_metadata_doc(
                [
                    {"id": 1, "name": "order_id", "type": "long", "doc": "Primary key"},
                    {"id": 2, "name": "customer_name", "type": "string"},
                    {
                        "id": 3,
                        "name": "tags",
                        "type": {"type": "list", "element": "string"},
                    },
                    {"id": 4, "name": "_dlt_load_id", "type": "string"},
                    {"id": 5, "name": "_dlt_id", "type": "string"},
                ]
            )
        }

        registered_entries: list[dict[str, Any]] = []
        ch_statements: list[str] = []

        def _fake_register_loaded(table: str, **kwargs: Any) -> int:
            # Exercise the real `register_loaded_table` with mocked ClickHouse I/O
            # so slug, title, row_count, and Lakekeeper-derived columns are all verified.
            return register_loaded_table(
                table,
                description=kwargs["description"],
                author=kwargs["author"],
                columns=kwargs["columns"],
                ch=kwargs["ch"],
                ch_exec=lambda _ch, sql: (ch_statements.append(sql), "42")[1],
                ensure_catalog_database=lambda _ch, _db: None,
                register=lambda **entry: registered_entries.append(entry),
            )

        with (
            patch(
                "dispar_orchestrate.maintenance.requests.post",
                return_value=_json_response({"access_token": "tok-1"}),
            ),
            patch(
                "dispar_orchestrate.maintenance.requests.get",
                side_effect=_mock_lakekeeper_get(["orders_2026"], metadata),
            ),
            patch(
                "dispar_orchestrate.bronze_reconcile.requests.get",
                side_effect=_mock_lakekeeper_get(["orders_2026"], metadata),
            ),
            patch.object(
                ClickHouseTarget,
                "query_json",
                new=_mock_ch_query_json(primary_rows=[], secondary_rows=[]),
            ),
        ):
            summary = reconcile_bronze_registry(
                build_op_context(), cfg, register_fn=_fake_register_loaded
            )

        self.assertEqual(summary["catalog_tables"], 1)
        self.assertEqual(summary["already_registered"], [])
        self.assertEqual(summary["registered"], ["orders_2026"])
        self.assertEqual(summary["skipped"], [])

        self.assertEqual(len(registered_entries), 1)
        entry = registered_entries[0]
        self.assertEqual(entry["slug"], "orders-2026")
        self.assertEqual(entry["title"], "Orders 2026")
        self.assertEqual(entry["bronze_table_name"], "orders_2026")
        self.assertEqual(entry["row_count"], 42)
        self.assertEqual(entry["author"], RECONCILE_AUTHOR)
        self.assertEqual(
            entry["columns"],
            [
                ("order_id", "long", "Primary key"),
                ("customer_name", "string", ""),
                ("tags", "list<string>", ""),
            ],
        )
        # Because columns came from Lakekeeper metadata, DESCRIBE TABLE was not needed,
        # and the row count used WHERE 1 (R11).
        self.assertEqual(len(ch_statements), 1)
        self.assertIn("WHERE 1", ch_statements[0])

    def test_already_registered_table_is_not_overwritten_or_reregistered(self) -> None:
        cfg = _make_config()
        metadata = {
            "missing_table": _table_metadata_doc(
                [{"id": 1, "name": "id", "type": "long"}]
            ),
        }
        register_mock = MagicMock(return_value=10)

        with (
            patch(
                "dispar_orchestrate.maintenance.requests.post",
                return_value=_json_response({"access_token": "tok-1"}),
            ),
            patch(
                "dispar_orchestrate.maintenance.requests.get",
                side_effect=_mock_lakekeeper_get(
                    ["curated_orders", "custom_slug_tbl", "missing_table"], metadata
                ),
            ),
            patch(
                "dispar_orchestrate.bronze_reconcile.requests.get",
                side_effect=_mock_lakekeeper_get(
                    ["curated_orders", "custom_slug_tbl", "missing_table"], metadata
                ),
            ),
            patch.object(
                ClickHouseTarget,
                "query_json",
                new=_mock_ch_query_json(
                    primary_rows=[
                        # Matched by table_name (even with a custom slug)
                        {"slug": "curated-custom", "table_name": "curated_orders"},
                        # Matched by derived slug
                        {"slug": "custom-slug-tbl", "table_name": "legacy_name"},
                    ],
                    secondary_rows=[],
                ),
            ),
        ):
            summary = reconcile_bronze_registry(
                build_op_context(), cfg, register_fn=register_mock
            )

        self.assertEqual(
            summary["already_registered"], ["curated_orders", "custom_slug_tbl"]
        )
        self.assertEqual(summary["registered"], ["missing_table"])
        self.assertEqual(summary["skipped"], [])
        register_mock.assert_called_once()
        self.assertEqual(register_mock.call_args.args[0], "missing_table")

    def test_secondary_registry_held_slug_is_skipped_cleanly_not_hijacked(self) -> None:
        cfg = _make_config()
        metadata = {
            "fresh_table": _table_metadata_doc(
                [{"id": 1, "name": "id", "type": "long"}]
            ),
            "raced_sec_table": _table_metadata_doc(
                [{"id": 1, "name": "id", "type": "long"}]
            ),
        }

        registered: list[str] = []

        def _register_with_race(table: str, **kwargs: Any) -> int:
            if table == "raced_sec_table":
                raise SlugConflictError("slug already in bronze_meta_sec")
            registered.append(table)
            return 5

        with (
            patch(
                "dispar_orchestrate.maintenance.requests.post",
                return_value=_json_response({"access_token": "tok-1"}),
            ),
            patch(
                "dispar_orchestrate.maintenance.requests.get",
                side_effect=_mock_lakekeeper_get(
                    ["sec_owned_table", "raced_sec_table", "fresh_table"], metadata
                ),
            ),
            patch(
                "dispar_orchestrate.bronze_reconcile.requests.get",
                side_effect=_mock_lakekeeper_get(
                    ["sec_owned_table", "raced_sec_table", "fresh_table"], metadata
                ),
            ),
            patch.object(
                ClickHouseTarget,
                "query_json",
                new=_mock_ch_query_json(
                    primary_rows=[],
                    secondary_rows=[
                        {"slug": "sec-owned-table", "table_name": "sec_owned_table"}
                    ],
                ),
            ),
        ):
            summary = reconcile_bronze_registry(
                build_op_context(), cfg, register_fn=_register_with_race
            )

        self.assertEqual(summary["registered"], ["fresh_table"])
        self.assertEqual(registered, ["fresh_table"])
        self.assertEqual(
            summary["skipped"],
            [
                {"table": "sec_owned_table", "reason": SKIP_REASON_SECONDARY_SLUG},
                {"table": "raced_sec_table", "reason": SKIP_REASON_SECONDARY_SLUG},
            ],
        )

    def test_single_failing_table_is_recorded_in_skipped_while_remaining_tables_still_register(
        self,
    ) -> None:
        cfg = _make_config()
        metadata = {
            "bad_metadata_tbl": _json_response({"error": "gone"}, status_code=404),
            "bad_write_tbl": _table_metadata_doc(
                [{"id": 1, "name": "id", "type": "long"}]
            ),
            "good_tbl": _table_metadata_doc(
                [{"id": 1, "name": "id", "type": "long"}]
            ),
        }

        registered: list[str] = []

        def _flaky_register(table: str, **kwargs: Any) -> int:
            if table == "bad_write_tbl":
                raise requests.ConnectionError("transient clickhouse hiccup")
            registered.append(table)
            return 7

        with (
            patch(
                "dispar_orchestrate.maintenance.requests.post",
                return_value=_json_response({"access_token": "tok-1"}),
            ),
            patch(
                "dispar_orchestrate.maintenance.requests.get",
                side_effect=_mock_lakekeeper_get(
                    ["Bad-Name", "bad_metadata_tbl", "bad_write_tbl", "good_tbl"],
                    metadata,
                ),
            ),
            patch(
                "dispar_orchestrate.bronze_reconcile.requests.get",
                side_effect=_mock_lakekeeper_get(
                    ["Bad-Name", "bad_metadata_tbl", "bad_write_tbl", "good_tbl"],
                    metadata,
                ),
            ),
            patch.object(
                ClickHouseTarget,
                "query_json",
                new=_mock_ch_query_json(primary_rows=[], secondary_rows=[]),
            ),
        ):
            summary = reconcile_bronze_registry(
                build_op_context(), cfg, register_fn=_flaky_register
            )

        self.assertEqual(summary["registered"], ["good_tbl"])
        self.assertEqual(registered, ["good_tbl"])
        self.assertEqual(
            summary["skipped"],
            [
                {"table": "Bad-Name", "reason": SKIP_REASON_INVALID_IDENTIFIER},
                {"table": "bad_metadata_tbl", "reason": SKIP_REASON_METADATA_UNREADABLE},
                {"table": "bad_write_tbl", "reason": SKIP_REASON_REGISTRATION_FAILED},
            ],
        )

    def test_missing_lakekeeper_credentials_raises_non_retryable_failure(self) -> None:
        cfg = _make_config(
            ch_oauth_client_id="", ch_oauth_server_uri="", lakekeeper_token=""
        )
        with self.assertRaises(Failure) as ctx:
            reconcile_bronze_registry(build_op_context(), cfg)
        self.assertFalse(ctx.exception.allow_retries)
        self.assertIn("CH_OAUTH_CLIENT_ID", ctx.exception.description or "")

    def test_lakekeeper_token_endpoint_auth_error_raises_non_retryable_failure(
        self,
    ) -> None:
        cfg = _make_config()
        with patch(
            "dispar_orchestrate.maintenance.requests.post",
            return_value=_json_response({"error": "unauthorized"}, status_code=401),
        ):
            with self.assertRaises(Failure) as ctx:
                reconcile_bronze_registry(build_op_context(), cfg)
        self.assertFalse(ctx.exception.allow_retries)
        self.assertIn("CH_OAUTH_SERVER_URI", ctx.exception.description or "")

    def test_clickhouse_auth_error_raises_non_retryable_failure(self) -> None:
        cfg = _make_config()
        err_resp = MagicMock()
        err_resp.status_code = 401
        err_resp.text = "Authentication failed"

        def _auth_fail(self: ClickHouseTarget, statement: str) -> list[dict[str, Any]]:
            raise requests.HTTPError("401 Unauthorized", response=err_resp)

        with (
            patch(
                "dispar_orchestrate.maintenance.requests.post",
                return_value=_json_response({"access_token": "tok-1"}),
            ),
            patch(
                "dispar_orchestrate.maintenance.requests.get",
                side_effect=_mock_lakekeeper_get(["orders"]),
            ),
            patch(
                "dispar_orchestrate.bronze_reconcile.requests.get",
                side_effect=_mock_lakekeeper_get(["orders"]),
            ),
            patch.object(ClickHouseTarget, "query_json", new=_auth_fail),
        ):
            with self.assertRaises(Failure) as ctx:
                reconcile_bronze_registry(build_op_context(), cfg)
        self.assertFalse(ctx.exception.allow_retries)
        self.assertIn("CH_URL", ctx.exception.description or "")

    def test_r10_schema_drift_error_raises_non_retryable_failure_instead_of_skipping(
        self,
    ) -> None:
        cfg = _make_config()
        metadata = {
            "orders": _table_metadata_doc([{"id": 1, "name": "id", "type": "long"}])
        }

        def _drift_register(table: str, **kwargs: Any) -> int:
            raise SchemaDriftError("R10 drift")

        with (
            patch(
                "dispar_orchestrate.maintenance.requests.post",
                return_value=_json_response({"access_token": "tok-1"}),
            ),
            patch(
                "dispar_orchestrate.maintenance.requests.get",
                side_effect=_mock_lakekeeper_get(["orders"], metadata),
            ),
            patch(
                "dispar_orchestrate.bronze_reconcile.requests.get",
                side_effect=_mock_lakekeeper_get(["orders"], metadata),
            ),
            patch.object(
                ClickHouseTarget,
                "query_json",
                new=_mock_ch_query_json(primary_rows=[], secondary_rows=[]),
            ),
        ):
            with self.assertRaises(Failure) as ctx:
                reconcile_bronze_registry(
                    build_op_context(), cfg, register_fn=_drift_register
                )
        self.assertFalse(ctx.exception.allow_retries)
        self.assertIn("R10 schema drift", ctx.exception.description or "")

    def test_missing_clickhouse_registry_table_is_treated_as_empty_so_fresh_stack_heals(
        self,
    ) -> None:
        cfg = _make_config()
        metadata = {
            "orders": _table_metadata_doc([{"id": 1, "name": "id", "type": "long"}])
        }
        missing_resp = MagicMock()
        missing_resp.status_code = 404
        missing_resp.text = "Code: 60. DB::Exception: UNKNOWN_TABLE"

        def _unknown_table(
            self: ClickHouseTarget, statement: str
        ) -> list[dict[str, Any]]:
            raise requests.HTTPError("404 Not Found", response=missing_resp)

        register_mock = MagicMock(return_value=1)

        with (
            patch(
                "dispar_orchestrate.maintenance.requests.post",
                return_value=_json_response({"access_token": "tok-1"}),
            ),
            patch(
                "dispar_orchestrate.maintenance.requests.get",
                side_effect=_mock_lakekeeper_get(["orders"], metadata),
            ),
            patch(
                "dispar_orchestrate.bronze_reconcile.requests.get",
                side_effect=_mock_lakekeeper_get(["orders"], metadata),
            ),
            patch.object(ClickHouseTarget, "query_json", new=_unknown_table),
        ):
            summary = reconcile_bronze_registry(
                build_op_context(), cfg, register_fn=register_mock
            )

        self.assertEqual(summary["registered"], ["orders"])
        register_mock.assert_called_once()

    def test_sensor_skips_cleanly_when_no_missing_tables_exist(self) -> None:
        cfg = _make_config()
        ctx = build_sensor_context(cursor="old-fingerprint")

        with (
            patch(
                "dispar_orchestrate.maintenance.requests.post",
                return_value=_json_response({"access_token": "tok-1"}),
            ),
            patch(
                "dispar_orchestrate.maintenance.requests.get",
                side_effect=_mock_lakekeeper_get(["orders"]),
            ),
            patch(
                "dispar_orchestrate.bronze_reconcile.requests.get",
                side_effect=_mock_lakekeeper_get(["orders"]),
            ),
            patch.object(
                ClickHouseTarget,
                "query_json",
                new=_mock_ch_query_json(
                    primary_rows=[{"slug": "orders", "table_name": "orders"}]
                ),
            ),
        ):
            result = evaluate_reconcile_sensor(ctx, cfg)

        self.assertIsInstance(result, SkipReason)
        # Cursor is cleared once everything is registered so a future restore re-triggers.
        self.assertEqual(ctx.cursor, "")

    def test_sensor_yields_run_request_with_stable_run_key_and_deduplicates_repeat_ticks(
        self,
    ) -> None:
        cfg = _make_config()

        with (
            patch(
                "dispar_orchestrate.maintenance.requests.post",
                return_value=_json_response({"access_token": "tok-1"}),
            ),
            patch(
                "dispar_orchestrate.maintenance.requests.get",
                side_effect=_mock_lakekeeper_get(["orders_b", "orders_a"]),
            ),
            patch(
                "dispar_orchestrate.bronze_reconcile.requests.get",
                side_effect=_mock_lakekeeper_get(["orders_b", "orders_a"]),
            ),
            patch.object(
                ClickHouseTarget,
                "query_json",
                new=_mock_ch_query_json(primary_rows=[], secondary_rows=[]),
            ),
        ):
            ctx1 = build_sensor_context()
            first = evaluate_reconcile_sensor(ctx1, cfg)
            self.assertIsInstance(first, RunRequest)
            assert isinstance(first, RunRequest)
            self.assertTrue(first.run_key and first.run_key.startswith("bronze-reconcile-"))
            self.assertEqual(first.tags.get("lakehouse/reconcile-missing-count"), "2")

            # Same missing set on the next tick with the updated cursor skips cleanly.
            ctx2 = build_sensor_context(cursor=ctx1.cursor)
            second = evaluate_reconcile_sensor(ctx2, cfg)
            self.assertIsInstance(second, SkipReason)

            # A fresh sensor context with the same missing set (even in reverse order)
            # produces the exact same deterministic run_key.
            ctx3 = build_sensor_context()
            third = evaluate_reconcile_sensor(ctx3, cfg)
            self.assertIsInstance(third, RunRequest)
            assert isinstance(third, RunRequest)
            self.assertEqual(third.run_key, first.run_key)

    def test_definitions_load_cleanly_and_expose_reconcile_job_schedule_and_sensor_running(
        self,
    ) -> None:
        jobs = {job.name: job for job in defs.resolve_all_job_defs()}
        self.assertIn(RECONCILE_JOB_NAME, jobs)
        reconcile_job = jobs[RECONCILE_JOB_NAME]
        self.assertEqual(
            reconcile_job.tags.get("lakehouse/serial"), RECONCILE_JOB_NAME
        )
        self.assertIn("dagster/max_runtime", reconcile_job.tags)

        sched = defs.resolve_schedule_def("bronze_registry_reconcile_schedule")
        self.assertEqual(sched.default_status, DefaultScheduleStatus.RUNNING)
        self.assertEqual(sched.job_name, RECONCILE_JOB_NAME)

        sens = defs.resolve_sensor_def("bronze_registry_reconcile_sensor")
        self.assertEqual(sens.default_status, DefaultSensorStatus.RUNNING)


if __name__ == "__main__":
    unittest.main()
