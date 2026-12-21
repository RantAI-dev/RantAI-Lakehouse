"""Unit tests for `dagster/dispar_orchestrate/agent_runs.py`'s schedule
factory (T3.3, copilot-operations-handover plan).

The non-negotiable property under test: Dagster evaluates every
job/schedule in ONE code location at once (`bronze_ingest_job`,
`bronze_maintenance_job`, `replication_slot_check_job`, `gold_export_job`
all live alongside `agent_run_job` — see `definitions.py`), so anything
this module does at import time (`agent_run_schedules =
build_agent_run_schedules(...)`) must NEVER raise — an unreachable
`lakehouse-api`, or one that answers 401, must still leave the whole code
location loadable, with zero agent schedules and a loud warning instead of
an exception.

No real network: `requests.get`/`requests.post` are monkeypatched with
canned responses/exceptions, the same style `test_maintenance.py` uses for
`_ch_query`.

Run with: `cd dagster && python -m unittest dispar_orchestrate.test_agent_runs -v`
"""

from __future__ import annotations

import unittest
from unittest import mock

import requests
from dagster import build_op_context

from dispar_orchestrate import agent_runs, module_gate


def _cfg(run_token: str = "a-real-token") -> agent_runs.AgentRunConfig:
    return agent_runs.AgentRunConfig(
        api_url="http://lakehouse-api.invalid:8080",
        run_token=run_token,
    )


class HeadersTest(unittest.TestCase):
    def test_empty_token_sends_no_headers(self) -> None:
        self.assertEqual(agent_runs._headers(_cfg(run_token="")), {})

    def test_set_token_sends_both_bearer_and_run_token_headers(self) -> None:
        headers = agent_runs._headers(_cfg(run_token="tok-123"))
        self.assertEqual(headers["Authorization"], "Bearer tok-123")
        self.assertEqual(headers["x-run-token"], "tok-123")


class FetchSchedulableEmployeesTest(unittest.TestCase):
    def setUp(self) -> None:
        module_gate.reset_logged_for_tests()

    def test_unset_token_returns_empty_list_with_no_http_call(self) -> None:
        with mock.patch.object(agent_runs.requests, "get") as mocked_get:
            result = agent_runs._fetch_schedulable_employees(_cfg(run_token=""))
        self.assertEqual(result, [])
        mocked_get.assert_not_called()

    def test_unreachable_api_returns_empty_list_and_does_not_raise(self) -> None:
        """Proves the "API is unreachable at code-load time" resilience
        case: a connection failure must degrade to zero schedules, never
        propagate."""
        with mock.patch.object(
            agent_runs.requests,
            "get",
            side_effect=requests.ConnectionError("connection refused"),
        ):
            result = agent_runs._fetch_schedulable_employees(_cfg())
        self.assertEqual(result, [])

    def test_unauthenticated_401_returns_empty_list_and_does_not_raise(self) -> None:
        """Proves the "API is unauthenticated at code-load time" resilience
        case: a 401 (wrong/stale `AGENT_RUN_TOKEN`) must degrade to zero
        schedules, never propagate."""
        response = mock.Mock(spec=requests.Response)
        response.raise_for_status.side_effect = requests.HTTPError(
            "401 Client Error: Unauthorized"
        )
        with mock.patch.object(agent_runs.requests, "get", return_value=response):
            result = agent_runs._fetch_schedulable_employees(_cfg())
        self.assertEqual(result, [])

    def test_non_json_body_returns_empty_list_and_does_not_raise(self) -> None:
        response = mock.Mock(spec=requests.Response)
        response.raise_for_status.return_value = None
        response.json.side_effect = ValueError("not json")
        with mock.patch.object(agent_runs.requests, "get", return_value=response):
            result = agent_runs._fetch_schedulable_employees(_cfg())
        self.assertEqual(result, [])

    def test_non_list_body_returns_empty_list_and_does_not_raise(self) -> None:
        response = mock.Mock(spec=requests.Response)
        response.raise_for_status.return_value = None
        response.json.return_value = {"not": "a list"}
        with mock.patch.object(agent_runs.requests, "get", return_value=response):
            result = agent_runs._fetch_schedulable_employees(_cfg())
        self.assertEqual(result, [])

    def test_filters_to_employees_with_a_schedule_cron(self) -> None:
        response = mock.Mock(spec=requests.Response)
        response.raise_for_status.return_value = None
        response.json.return_value = [
            {"id": "emp-a", "scheduleCron": "0 6 * * *"},
            {"id": "emp-b", "scheduleCron": None},
            {"id": "emp-c"},
            {"id": "emp-d", "scheduleCron": "0 7 * * *"},
        ]
        with mock.patch.object(agent_runs.requests, "get", return_value=response):
            result = agent_runs._fetch_schedulable_employees(_cfg())
        self.assertEqual([e["id"] for e in result], ["emp-a", "emp-d"])

    def test_sends_the_bearer_credential_it_authenticates_with(self) -> None:
        response = mock.Mock(spec=requests.Response)
        response.raise_for_status.return_value = None
        response.json.return_value = []
        with mock.patch.object(agent_runs.requests, "get", return_value=response) as mocked_get:
            agent_runs._fetch_schedulable_employees(_cfg(run_token="tok-xyz"))
        _, kwargs = mocked_get.call_args
        self.assertEqual(kwargs["headers"]["Authorization"], "Bearer tok-xyz")
        self.assertEqual(kwargs["headers"]["x-run-token"], "tok-xyz")

    def test_a_404_module_disabled_returns_no_schedules_and_logs_once(self) -> None:
        response = mock.Mock(spec=requests.Response)
        response.status_code = 404
        response.json.return_value = {
            "error": "module_disabled",
            "message": "This feature is switched off on this installation.",
        }
        response.raise_for_status.side_effect = AssertionError(
            "raise_for_status must not run on module_disabled"
        )
        with mock.patch.object(
            agent_runs.requests, "get", return_value=response
        ):
            with self.assertLogs("dispar_orchestrate.module_gate", level="WARNING") as logs:
                first = agent_runs._fetch_schedulable_employees(_cfg())
                second = agent_runs._fetch_schedulable_employees(_cfg())
        self.assertEqual(first, [])
        self.assertEqual(second, [])
        self.assertEqual(len(logs.records), 1)
        self.assertIn("module_disabled", logs.records[0].getMessage())
        self.assertIn("intelligence", logs.records[0].getMessage())


class BuildAgentRunSchedulesTest(unittest.TestCase):
    def test_builds_one_schedule_definition_per_schedulable_employee(self) -> None:
        response = mock.Mock(spec=requests.Response)
        response.raise_for_status.return_value = None
        response.json.return_value = [
            {"id": "emp-daily-quality-check", "scheduleCron": "0 6 * * *"},
        ]
        with mock.patch.object(agent_runs.requests, "get", return_value=response):
            schedules = agent_runs.build_agent_run_schedules(_cfg())
        self.assertEqual(len(schedules), 1)
        schedule = schedules[0]
        self.assertEqual(schedule.name, "agent_run_schedule__emp_daily_quality_check")
        self.assertEqual(schedule.cron_schedule, "0 6 * * *")
        self.assertEqual(schedule.job_name, "agent_run_job")

    def test_unreachable_api_builds_zero_schedules_without_raising(self) -> None:
        """The end-to-end resilience proof at the public entry point this
        module's own top-level `agent_run_schedules = ...` line calls:
        an unreachable API must not raise out of `build_agent_run_schedules`,
        the exact call `agent_runs.py` makes at module-import (Dagster
        code-load) time."""
        with mock.patch.object(
            agent_runs.requests,
            "get",
            side_effect=requests.ConnectionError("connection refused"),
        ):
            schedules = agent_runs.build_agent_run_schedules(_cfg())
        self.assertEqual(schedules, [])

    def test_unauthenticated_api_builds_zero_schedules_without_raising(self) -> None:
        """Same proof as above, for a 401 rather than a connection
        failure — both are code-load-time conditions this module must
        survive with zero schedules, per the module doc comment."""
        response = mock.Mock(spec=requests.Response)
        response.raise_for_status.side_effect = requests.HTTPError(
            "401 Client Error: Unauthorized"
        )
        with mock.patch.object(agent_runs.requests, "get", return_value=response):
            schedules = agent_runs.build_agent_run_schedules(_cfg())
        self.assertEqual(schedules, [])

    def test_unset_token_builds_zero_schedules_with_no_http_call(self) -> None:
        """Schedules stay inert when the token is unset — no call is even
        attempted."""
        with mock.patch.object(agent_runs.requests, "get") as mocked_get:
            schedules = agent_runs.build_agent_run_schedules(_cfg(run_token=""))
        self.assertEqual(schedules, [])
        mocked_get.assert_not_called()


def _conflict_response(
    json_body: object = None, json_error: Exception | None = None
) -> mock.Mock:
    """A mocked 409 from `post_run`, with the body `response.json()` returns."""
    response = mock.Mock(spec=requests.Response)
    response.status_code = 409
    if json_error is not None:
        response.json.side_effect = json_error
    else:
        response.json.return_value = json_body
    return response


class RunAgentEmployeeConflictReasonTest(unittest.TestCase):
    """The 409 branch of `run_agent_employee` records the API's own `error`
    sentence as the skip reason (SEC-76), so an agent with no organisation
    is not reported as suspended."""

    def _run_and_record_skip(self, response: mock.Mock) -> list[str]:
        with (
            mock.patch.object(agent_runs, "post_run", return_value=response),
            mock.patch.object(agent_runs, "ClickHouseTarget"),
            mock.patch.object(agent_runs, "record_maintenance_run") as record,
        ):
            agent_runs.run_agent_employee(
                build_op_context(op_config={"employee_id": "emp-x"})
            )
        record.assert_called_once()
        return record.call_args.kwargs["skipped_verbs"]

    def test_a_409_for_a_suspended_employee_records_the_api_sentence_as_the_reason(
        self,
    ) -> None:
        response = _conflict_response(
            json_body={"error": 'Employee emp-x has status "paused" and cannot be run'}
        )
        self.assertEqual(
            self._run_and_record_skip(response),
            ['run_skipped: Employee emp-x has status "paused" and cannot be run'],
        )

    def test_a_409_for_an_agent_with_no_organisation_records_that_sentence_not_suspended(
        self,
    ) -> None:
        response = _conflict_response(
            json_body={"error": "this agent has no organisation; set one before it runs"}
        )
        self.assertEqual(
            self._run_and_record_skip(response),
            ["run_skipped: this agent has no organisation; set one before it runs"],
        )

    def test_a_409_without_a_readable_error_string_records_the_fallback_reason(
        self,
    ) -> None:
        cases = {
            "the body is not JSON": _conflict_response(
                json_error=ValueError("Expecting value")
            ),
            "the body has no error key": _conflict_response(
                json_body={"detail": "something else"}
            ),
        }
        for label, response in cases.items():
            with self.subTest(label):
                self.assertEqual(
                    self._run_and_record_skip(response),
                    ["run_skipped: the agent cannot run now (409)"],
                )

    def test_a_404_module_disabled_is_a_clean_skip_not_a_failure(self) -> None:
        module_gate.reset_logged_for_tests()
        response = mock.Mock(spec=requests.Response)
        response.status_code = 404
        response.json.return_value = {
            "error": "module_disabled",
            "message": "This feature is switched off on this installation.",
        }
        response.raise_for_status.side_effect = AssertionError(
            "raise_for_status must not run on module_disabled"
        )
        with (
            mock.patch.object(agent_runs, "post_run", return_value=response),
            mock.patch.object(agent_runs, "ClickHouseTarget"),
            mock.patch.object(agent_runs, "record_maintenance_run") as record,
        ):
            context = build_op_context(op_config={"employee_id": "emp-x"})
            first = agent_runs.run_agent_employee(context)
            second = agent_runs.run_agent_employee(context)

        self.assertEqual(first["outcome"], "skipped_module_disabled")
        self.assertEqual(second["outcome"], "skipped_module_disabled")
        record.assert_called()
        self.assertEqual(record.call_args.kwargs["skipped_verbs"], ["module_disabled"])


if __name__ == "__main__":
    unittest.main()
