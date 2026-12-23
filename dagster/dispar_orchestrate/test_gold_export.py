"""Unit tests for `gold_export.py`'s scheduled trigger (WS6).

This module tests the schedule's own shape — that it exists, fires on
the documented cadence, and is registered `DefaultScheduleStatus.RUNNING`
(the same convention `bronze_maintenance_schedule`,
`capacity_snapshot_schedule`, and `alerts_run_schedule` already follow,
and for the same reason: a schedule created stopped never fires until
someone notices and toggles it in the Dagster UI, and from the outside a
stopped schedule looks identical to a healthy one. `default_status` must
be passed the `DefaultScheduleStatus` enum member, not a bare string —
the installed Dagster version raises
`dagster._core.errors.ParameterCheckError` for a string (confirmed by
running the check directly against this venv before writing this test;
`test_alerts_run.py`'s WS0 fix hit the identical failure) — plus the
auth headers the scheduled request carries (gold-publish-per-mart plan
T1: the same `GOLD_EXPORT_RUN_TOKEN` value must go out as BOTH the
`Authorization: Bearer` credential that clears `auth_gate`'s
`RequiresAuth` floor — `bootstrap_gold_export_service` in
`lakehouse-api::main` mints the matching identity at API boot — and the
`x-run-token` header that satisfies `check_export_token`'s token branch).

The fan-out tests drive the rebuilt `gold_export_job` end-to-end via
`execute_in_process` (no network, no real `lakehouse-api`), inspecting
the events Dagster emits so a failed mart is its own failed step and an
HTTP error still records a `maintenance_run` failure row.

`DATA-66` retired the after-authored sensor (its job is now the authored
op's own ask plus `iceberg_sync_sensor`), so the fan-out here exports
only `GOLD_EXPORT_MARTS` entries that are not an enabled console
publication.
"""

from __future__ import annotations

import os
import unittest
from unittest import mock
from unittest.mock import MagicMock

import requests

from dagster import (
    AssetMaterialization,
    DefaultScheduleStatus,
    Failure,
    RunRequest,
    build_op_context,
)

from dispar_orchestrate import gold_export, module_gate
from dispar_orchestrate.gold_export import (
    GoldExportConfig,
    InvalidKeepCopiesError,
    InvalidOrphanMinAgeError,
    INVALID_ORPHAN_MIN_AGE_REASON,
    _headers,
    gold_export_job,
    gold_export_schedule,
    parse_gold_keep_copies,
    parse_gold_orphan_min_age_seconds,
)


def _cfg(run_token: str = "a-real-token") -> GoldExportConfig:
    return GoldExportConfig(
        ch=None,  # type: ignore[arg-type]
        api_url="http://lakehouse-api.invalid:8080",
        marts=[],
        run_token=run_token,
        # `SEC-37`: the two S3 credentials are required dataclass fields now
        # (no `rustfsadmin` default); these tests never reach S3.
        rustfs_access_key="test-access-key",
        rustfs_secret_key="test-secret-key",
    )


class _FakeContext:
    """A minimal stand-in for Dagster's op `context`: only `log.info` is
    exercised by `export_one_mart`."""

    def __init__(self) -> None:
        self.log = MagicMock()


class GoldExportConfigFromEnvTests(unittest.TestCase):
    """`SEC-37`: `from_env` used to fall back to the literal `rustfsadmin`
    for the two S3 credentials. It must name the unset variable and fail
    (`Failure`, config — no retry helps), never build a config from a
    credential written in the repository."""

    def test_from_env_names_an_unset_s3_access_key_and_does_not_default_one(
        self,
    ) -> None:
        with mock.patch.dict(
            os.environ, {"CONNECTOR_S3_SECRET_KEY": "a-real-secret"}, clear=True
        ):
            with self.assertRaises(Failure) as raised:
                GoldExportConfig.from_env()
        self.assertIn("CONNECTOR_S3_ACCESS_KEY", str(raised.exception))

    def test_from_env_names_an_unset_s3_secret_key_and_does_not_default_one(
        self,
    ) -> None:
        with mock.patch.dict(
            os.environ, {"CONNECTOR_S3_ACCESS_KEY": "a-real-key"}, clear=True
        ):
            with self.assertRaises(Failure) as raised:
                GoldExportConfig.from_env()
        self.assertIn("CONNECTOR_S3_SECRET_KEY", str(raised.exception))


class GoldExportHeaderTests(unittest.TestCase):
    """gold-publish-per-mart plan T1: `auth_gate`'s `RequiresAuth` floor
    runs before `check_export_token`'s own token check, so the scheduled
    request must carry the shared token BOTH ways (bearer credential for
    the floor, `x-run-token` for the handler gate) — the exact shape
    `alerts_run.py::_headers` already uses."""

    def test_set_token_sends_both_bearer_and_run_token_headers(self) -> None:
        headers = _headers(_cfg(run_token="tok-123"))
        self.assertEqual(headers["Authorization"], "Bearer tok-123")
        self.assertEqual(headers["x-run-token"], "tok-123")

    def test_unset_token_sends_no_headers(self) -> None:
        self.assertEqual(_headers(_cfg(run_token="")), {})

    def test_export_one_mart_posts_with_both_headers_and_timeout(self) -> None:
        """The header pair actually flows through `export_one_mart`'s
        POST — not just through `_headers` in isolation — and the
        scheduled request carries `ifChanged=true` (plan T4): only the
        schedule measures before it writes; the manual console trigger
        sends no such parameter."""
        response = mock.Mock(spec=requests.Response)
        response.raise_for_status.return_value = None
        response.json.return_value = {"rowsExported": 5}

        with mock.patch.object(
            gold_export.requests, "post", return_value=response
        ) as mocked_post:
            body = gold_export.export_one_mart(_cfg(run_token="tok-xyz"), "mart_a")

        mocked_post.assert_called_once_with(
            "http://lakehouse-api.invalid:8080/api/gold/export/mart_a",
            params={"ifChanged": "true"},
            headers={
                "x-run-token": "tok-xyz",
                "Authorization": "Bearer tok-xyz",
            },
            timeout=60,
        )
        self.assertEqual(body, {"rowsExported": 5})

    def test_export_one_mart_raises_module_disabled_skip_on_404(self) -> None:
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
            gold_export.requests, "post", return_value=response
        ):
            with self.assertRaises(module_gate.ModuleDisabledError) as raised:
                gold_export.export_one_mart(_cfg(), "mart_a")
        self.assertEqual(raised.exception.feature, "gold_exports")

    def test_list_gold_marts_skips_cleanly_when_the_module_is_disabled(self) -> None:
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
        context = build_op_context()
        with mock.patch.object(
            gold_export.GoldExportConfig, "from_env", return_value=_cfg()
        ), mock.patch.object(
            gold_export.requests, "get", return_value=response
        ), mock.patch.object(
            gold_export.module_gate, "log_module_disabled_once"
        ) as logged:
            self.assertEqual(list(gold_export.list_gold_marts(context)), [])
        logged.assert_called_once()
        self.assertEqual(logged.call_args.args[0], "gold_exports")

    def test_export_gold_mart_skips_cleanly_when_the_module_is_disabled(self) -> None:
        module_gate.reset_logged_for_tests()
        err = module_gate.ModuleDisabledError(
            "gold_exports", "/api/gold/export/mart_a"
        )
        cfg = mock.Mock(marts=["mart_a"], ch=None)
        context = build_op_context()
        with mock.patch.object(
            gold_export.GoldExportConfig, "from_env", return_value=cfg
        ), mock.patch.object(
            gold_export, "export_one_mart", side_effect=err
        ), mock.patch.object(
            gold_export.module_gate, "log_module_disabled_once"
        ) as logged:
            body = gold_export.export_gold_mart(context, "mart_a")
        self.assertEqual(body, {"skipped": True, "reason": "module_disabled"})
        logged.assert_called_once()
        self.assertEqual(logged.call_args.args[0], "gold_exports")

    def test_enabled_publications_are_fetched_with_the_same_auth_headers(self) -> None:
        """`list_gold_marts` reads the enabled mart list from
        `GET /api/gold/publications` (plan T5), which is a
        `RequiresAuth` route — the same two-header credential the POST
        carries must go out on this read too."""
        response = mock.Mock(spec=requests.Response)
        response.raise_for_status.return_value = None
        response.json.return_value = {"publications": [{"mart": "mart_a"}]}

        with mock.patch.object(
            gold_export.requests, "get", return_value=response
        ) as mocked_get:
            marts = gold_export._enabled_publication_marts(
                _cfg(run_token="tok-xyz")
            )

        mocked_get.assert_called_once_with(
            "http://lakehouse-api.invalid:8080/api/gold/publications",
            headers={
                "x-run-token": "tok-xyz",
                "Authorization": "Bearer tok-xyz",
            },
            timeout=30,
        )
        self.assertEqual(marts, ["mart_a"])

    def test_a_publications_response_without_a_list_is_a_non_retryable_failure(
        self,
    ) -> None:
        """A body without the `publications` list is a protocol error, not
        a transient blip — a retry would read the same wrong shape, so it
        is a `Failure(allow_retries=False)`. Crucially it raises at all:
        a malformed answer must never degrade into "zero marts", which
        would silently skip every export."""
        response = mock.Mock(spec=requests.Response)
        response.raise_for_status.return_value = None
        response.json.return_value = {"unexpected": True}

        with mock.patch.object(gold_export.requests, "get", return_value=response):
            with self.assertRaises(gold_export.Failure) as ctx:
                gold_export._enabled_publication_marts(_cfg())

        self.assertFalse(ctx.exception.allow_retries)


class GoldExportScheduleTests(unittest.TestCase):
    def test_the_schedule_targets_the_gold_export_job(self) -> None:
        self.assertIs(gold_export_schedule.job, gold_export_job)

    def test_the_schedule_fires_daily_at_04_00(self) -> None:
        self.assertEqual(gold_export_schedule.cron_schedule, "0 4 * * *")

    def test_the_schedule_default_status_is_running_not_a_bare_string(self) -> None:
        # A bare "RUNNING" string satisfies neither `is` nor equality
        # against the enum member the way a careless `== "RUNNING"` check
        # might suggest — assert the real enum object, matching how the
        # installed Dagster version itself validates the constructor
        # argument (ParameterCheckError otherwise).
        self.assertIs(gold_export_schedule.default_status, DefaultScheduleStatus.RUNNING)


class GoldExportFanOutTest(unittest.TestCase):
    """PART A of `parts/1b-dagster-one-op-per-unit-and-retries.md`:
    `gold_export_job` is rebuilt as `list_gold_marts` (fan-out) ->
    `export_gold_mart` (mapped, one step per mart) ->
    `summarize_gold_export` (collect). A failed mart is its own failed
    step, so re-running from failure redoes only what failed."""

    def test_two_marts_yield_two_mapped_steps_with_their_keys(self) -> None:
        from dispar_orchestrate import gold_export

        cfg = mock.Mock(marts=["mart_a", "mart_b"], ch=None)
        bodies = {"mart_a": {"rowsExported": 7}, "mart_b": {"rowsExported": 3}}
        with mock.patch.object(gold_export.GoldExportConfig, "from_env", return_value=cfg), \
                mock.patch.object(gold_export, "_enabled_publication_marts", return_value=[]), \
                mock.patch.object(gold_export, "export_one_mart", side_effect=lambda c, m: bodies[m]), \
                mock.patch.object(gold_export, "record_maintenance_run") as mocked_record:
            result = gold_export_job.execute_in_process(raise_on_error=False)

        self.assertTrue(result.success)
        step_keys = {e.step_key for e in result.all_events if e.event_type_value == "STEP_SUCCESS"}
        self.assertIn("export_gold_mart[mart_a]", step_keys)
        self.assertIn("export_gold_mart[mart_b]", step_keys)
        self.assertIn("list_gold_marts", step_keys)
        self.assertIn("summarize_gold_export", step_keys)
        # A real rows count yields a real materialization on that step.
        # Dagster's top-level `DagsterEvent` only carries typed handles;
        # the asset materialization's `metadata` dict lives on
        # `event_specific_data.materialization` -- accessed here instead
        # of `e.metadata`, which the event does not expose.
        materials = [
            (
                e.step_key,
                e.asset_key.to_user_string(),
                e.event_specific_data.materialization.metadata["rows"].value,
            )
            for e in result.all_events
            if e.event_type_value == "ASSET_MATERIALIZATION"
        ]
        self.assertIn(("export_gold_mart[mart_a]", "gold/mart_a", 7), materials)
        self.assertIn(("export_gold_mart[mart_b]", "gold/mart_b", 3), materials)
        # Two succeeded marts -> two maintenance_run rows, both with the
        # exact `rows_exported=...` message format the old op also wrote.
        rows_seen = [call.kwargs.get("skipped_verbs") for call in mocked_record.call_args_list]
        self.assertIn(["rows_exported=7"], rows_seen)
        self.assertIn(["rows_exported=3"], rows_seen)

    def test_an_http_error_is_bare_re_raised_not_wrapped_in_a_failure(self) -> None:
        """PART D of `parts/1b-dagster-one-op-per-unit-and-retries.md`:
        `export_gold_mart` does NOT wrap an HTTP error in
        `Failure(allow_retries=False)` -- it bare re-raises so
        `DEFAULT_RETRY_POLICY` can retry a transient 5xx (busy
        ClickHouse on the `lakehouse-api` side, the canonical case
        the plan names). The failure row is written first so the
        governance surface sees the failure immediately, not only
        after the policy's retries have all come up empty.

        Driving `export_gold_mart` directly via `build_op_context` is
        the only fast way to assert the not-wrapped contract: an
        in-process `execute_in_process` against `DEFAULT_RETRY_POLICY`
        would sleep 30s + 60s on a retryable HTTPError -- which is
        the policy's job, not the test's, and would push the suite
        past the minute."""
        import requests

        from dispar_orchestrate import gold_export

        cfg = mock.Mock(marts=["mart_a"], ch=None)
        err = requests.HTTPError("500 Server Error: backend down")
        err.response = mock.Mock(text="boom")
        with mock.patch.object(gold_export.GoldExportConfig, "from_env", return_value=cfg), \
                mock.patch.object(gold_export, "export_one_mart", side_effect=err), \
                mock.patch.object(gold_export, "record_maintenance_run") as mocked_record:
            with self.assertRaises(requests.HTTPError) as ctx:
                gold_export.export_gold_mart(build_op_context(), "mart_a")

        # The raised exception IS the HTTPError (not a `Failure`).
        self.assertIs(ctx.exception, err)
        # The failure row was recorded before the re-raise -- the
        # governance surface sees it immediately, not only after the
        # policy's retries have all come up empty.
        self.assertEqual(mocked_record.call_count, 1)
        skip = mocked_record.call_args.kwargs["skipped_verbs"]
        self.assertTrue(
            skip and skip[0].startswith("export_failed:"), skip
        )

    def test_a_failing_mart_fails_only_its_step_and_does_not_stop_the_others(
        self,
    ) -> None:
        """Fan-out isolation is a property of the fan-out itself, not
        of the error type -- `list_gold_marts()` -> `export_gold_mart[<key>].map(...)`
        -> `.collect()` runs each mapped step in its own failure unit,
        so one step's failure cannot block the others' success. The
        test drives `export_one_mart` to raise `Failure(allow_retries=False)`
        for one mart only so the mapped step fails on the first
        attempt -- this is the `DEFAULT_RETRY_POLICY` short-circuit
        path, not the policy's retry path, and is the only way to
        keep the suite runtime fast."""
        from dispar_orchestrate import gold_export

        cfg = mock.Mock(marts=["mart_a", "mart_b"], ch=None)

        def fake_export(_cfg, mart):
            if mart == "mart_a":
                raise gold_export.Failure(
                    "simulated per-mart failure", allow_retries=False
                )
            return {"rowsExported": 11}

        with mock.patch.object(gold_export.GoldExportConfig, "from_env", return_value=cfg), \
                mock.patch.object(gold_export, "_enabled_publication_marts", return_value=[]), \
                mock.patch.object(gold_export, "export_one_mart", side_effect=fake_export), \
                mock.patch.object(gold_export, "record_maintenance_run") as mocked_record:
            result = gold_export_job.execute_in_process(raise_on_error=False)

        self.assertFalse(result.success)
        failed = {e.step_key for e in result.all_events if e.event_type_value == "STEP_FAILURE"}
        succeeded = {e.step_key for e in result.all_events if e.event_type_value == "STEP_SUCCESS"}
        # Fan-out isolation: mart_a's mapped step failed; mart_b's
        # mapped step still succeeded. This is true regardless of the
        # error type, because the `.map(...)` form runs each step in
        # its own failure unit.
        self.assertIn("export_gold_mart[mart_a]", failed)
        self.assertIn("export_gold_mart[mart_b]", succeeded)
        # One maintenance_run row for the successful mart (the failed
        # mart's mapped step fails BEFORE this op reaches the
        # `record_maintenance_run` call -- that path is exercised by
        # `test_an_http_error_is_bare_re_raised_not_wrapped_in_a_failure`
        # above).
        recorded_skips = [call.kwargs.get("skipped_verbs") for call in mocked_record.call_args_list]
        self.assertIn(["rows_exported=11"], recorded_skips)

    def test_two_marts_that_collide_after_sanitization_raise_a_failure(self) -> None:
        """The mapping_key is the mart name with every character outside
        `[A-Za-z0-9_]` replaced by `_`. Two marts that collide after
        that mapping would mean a single Dagster step doing two
        mart's work -- which Dagster refuses, and this test refuses
        first, with a non-retryable `Failure` naming both."""
        from dispar_orchestrate import gold_export

        cfg = mock.Mock(marts=["mart-a", "mart.a"], ch=None)  # both -> mart_a
        with mock.patch.object(gold_export.GoldExportConfig, "from_env", return_value=cfg), \
                mock.patch.object(gold_export, "_enabled_publication_marts", return_value=[]):
            # `list_gold_marts` is a `DynamicOut` op, so invoking it
            # returns a generator -- the body (including the
            # collision-time `raise Failure`) only executes when the
            # generator is exhausted, which `list()` here does.
            gen = gold_export.list_gold_marts(build_op_context())
            with self.assertRaises(gold_export.Failure) as ctx:
                list(gen)
        self.assertIn("mart-a", str(ctx.exception))
        self.assertIn("mart.a", str(ctx.exception))
        self.assertFalse(ctx.exception.allow_retries)

    def test_nothing_enabled_and_no_override_runs_a_successful_zero_step_job(
        self,
    ) -> None:
        """The empty union is a real, honest outcome, not an error: a
        fresh deployment with nothing switched on and no override must
        produce a run that SUCCEEDS with zero mapped export steps (the
        plan's "empty fan-out finishes" acceptance) — never a failed run,
        which would page someone for a nothing (Dagster 1.13.20)."""
        from dispar_orchestrate import gold_export

        cfg = mock.Mock(marts=[], ch=None)
        with mock.patch.object(gold_export.GoldExportConfig, "from_env", return_value=cfg), \
                mock.patch.object(gold_export, "_enabled_publication_marts", return_value=[]), \
                mock.patch.object(gold_export, "export_one_mart") as mocked_export:
            result = gold_export_job.execute_in_process(raise_on_error=False)

        self.assertTrue(result.success)
        export_steps = {
            e.step_key
            for e in result.all_events
            if e.event_type_value == "STEP_SUCCESS" and e.step_key.startswith("export_gold_mart[")
        }
        self.assertEqual(export_steps, set())
        mocked_export.assert_not_called()
        self.assertIn("summarize_gold_export", {
            e.step_key for e in result.all_events if e.event_type_value == "STEP_SUCCESS"
        })

    def test_an_env_mart_that_is_an_enabled_publication_is_not_exported(self) -> None:
        """`DATA-66` D9 (feature page decision 12): a table switched on in
        the console follows its own sync mode, so the nightly run must not
        export it behind that choice's back. The env list is exported only
        for entries that are NOT an enabled Gold publication; a Silver
        publication of the same bare name does not hide the Gold entry."""
        from dispar_orchestrate import gold_export

        cfg = mock.Mock(marts=["mart_b", "mart_env_only", "mart_silver_too"], ch=None)
        exported: list[str] = []

        def fake_export(_cfg, mart):
            exported.append(mart)
            return {"rowsExported": 1}

        enabled = gold_export.PublicationMarts(
            ["mart_a", "mart_b", "mart_silver_too"],
            [
                gold_export.MartExportTarget("mart_a", "gold"),
                gold_export.MartExportTarget("mart_b", "gold"),
                gold_export.MartExportTarget("mart_silver_too", "silver"),
            ],
        )
        with mock.patch.object(gold_export.GoldExportConfig, "from_env", return_value=cfg), \
                mock.patch.object(
                    gold_export, "_enabled_publication_marts", return_value=enabled
                ), \
                mock.patch.object(gold_export, "export_one_mart", side_effect=fake_export), \
                mock.patch.object(gold_export, "record_maintenance_run"):
            result = gold_export_job.execute_in_process(raise_on_error=False)

        self.assertTrue(result.success)
        # mart_b is a Gold console publication -> dropped; mart_a has no env
        # entry -> not exported by this run; the Silver publication of
        # `mart_silver_too` does not hide the Gold env entry.
        self.assertEqual(sorted(exported), ["mart_env_only", "mart_silver_too"])

    def test_a_skipped_mart_records_unchanged_and_emits_no_materialization(
        self,
    ) -> None:
        """A `{skipped: true}` answer is the schedule's everyday success
        path (plan T4): it gets its `maintenance_run` row with
        `skipped_verbs=["unchanged"]` — the honest ledger of "looked,
        nothing to do" — but no `AssetMaterialization`, because nothing
        was written to Iceberg, and the run still succeeds."""
        from dispar_orchestrate import gold_export

        cfg = mock.Mock(marts=["mart_a"], ch=None)
        with mock.patch.object(gold_export.GoldExportConfig, "from_env", return_value=cfg), \
                mock.patch.object(gold_export, "_enabled_publication_marts", return_value=[]), \
                mock.patch.object(
                    gold_export,
                    "export_one_mart",
                    return_value={"skipped": True, "reason": "unchanged since 2026-10-02"},
                ), \
                mock.patch.object(gold_export, "record_maintenance_run") as mocked_record:
            result = gold_export_job.execute_in_process(raise_on_error=False)

        self.assertTrue(result.success)
        self.assertIn("export_gold_mart[mart_a]", {
            e.step_key for e in result.all_events if e.event_type_value == "STEP_SUCCESS"
        })
        self.assertEqual(mocked_record.call_args.kwargs["skipped_verbs"], ["unchanged"])
        self.assertEqual(
            [e for e in result.all_events if e.event_type_value == "ASSET_MATERIALIZATION"],
            [],
        )

    def test_a_failed_publications_fetch_fails_the_run_instead_of_exporting_nothing(
        self,
    ) -> None:
        """`GET /api/gold/publications` going down must never look like
        "nothing is enabled": the fetch raises bare (retryable by
        `DEFAULT_RETRY_POLICY`), the run fails, and no export step runs —
        the silent-degradation direction is the one outcome this op
        refuses."""
        from dispar_orchestrate import gold_export

        cfg = mock.Mock(marts=[], ch=None)
        err = requests.HTTPError("503 Server Error: api down")
        err.response = mock.Mock(text="boom")
        with mock.patch.object(gold_export.GoldExportConfig, "from_env", return_value=cfg), \
                mock.patch.object(gold_export, "_enabled_publication_marts", side_effect=err):
            gen = gold_export.list_gold_marts(build_op_context())
            with self.assertRaises(requests.HTTPError) as ctx:
                list(gen)

        self.assertIs(ctx.exception, err)

    def test_a_non_ascii_letter_is_replaced_with_an_underscore_for_dagsters_charset(self) -> None:
        """Dagster's `check_valid_chars` requires `^[A-Za-z0-9_]+$`.
        `str.isalnum()` is True for non-ASCII letters (`"é".isalnum()`,
        `"²".isalnum()`), so the helper must use the exact ASCII rule
        -- not `c.isalnum()`. This pins that contract: the helper turns
        a non-ASCII letter into `_`, not into itself."""
        from dispar_orchestrate import gold_export

        self.assertEqual(gold_export._sanitize_mapping_key("café"), "caf_")
        self.assertEqual(gold_export._sanitize_mapping_key("x²"), "x_")
        self.assertEqual(gold_export._sanitize_mapping_key("plain_ok"), "plain_ok")

    def test_an_http_409_is_a_skip_not_a_failure(self) -> None:
        """PR slice C review C-B1: a 409 from the API's single-flight lock
        (export of this mart already running) is a skip — records
        `skipped_verbs=["already_running"]`, emits no
        `AssetMaterialization`, returns without raising."""
        import requests

        from dispar_orchestrate import gold_export

        cfg = mock.Mock(marts=["mart_a"], ch=None)
        err = requests.HTTPError("409 Conflict: export of mart_a already running")
        resp = mock.Mock(spec=requests.Response)
        resp.status_code = 409
        err.response = resp
        with mock.patch.object(gold_export.GoldExportConfig, "from_env", return_value=cfg), \
                mock.patch.object(gold_export, "export_one_mart", side_effect=err), \
                mock.patch.object(gold_export, "record_maintenance_run") as mocked_record:
            body = gold_export.export_gold_mart(build_op_context(), "mart_a")

        self.assertEqual(body, {"skipped": True, "reason": "already_running"})
        self.assertEqual(mocked_record.call_count, 1)
        self.assertEqual(
            mocked_record.call_args.kwargs["skipped_verbs"], ["already_running"]
        )


class GoldKeepCopiesParsingTests(unittest.TestCase):
    """DATA-2 T2 (D4): parse GOLD_KEEP_COPIES setting as integer >= 1.
    Values 7 and 1 parse successfully; 0, -1, x, empty, None fail with
    fixed reason 'invalid GOLD_KEEP_COPIES'.
    """

    def test_parses_seven(self) -> None:
        self.assertEqual(parse_gold_keep_copies("7"), 7)
        self.assertEqual(parse_gold_keep_copies(7), 7)

    def test_parses_one(self) -> None:
        self.assertEqual(parse_gold_keep_copies("1"), 1)
        self.assertEqual(parse_gold_keep_copies(1), 1)

    def test_zero_rejected(self) -> None:
        with self.assertRaises(InvalidKeepCopiesError) as ctx:
            parse_gold_keep_copies("0")
        self.assertEqual(str(ctx.exception), "invalid GOLD_KEEP_COPIES")
        with self.assertRaises(InvalidKeepCopiesError):
            parse_gold_keep_copies(0)

    def test_negative_rejected(self) -> None:
        with self.assertRaises(InvalidKeepCopiesError) as ctx:
            parse_gold_keep_copies("-1")
        self.assertEqual(str(ctx.exception), "invalid GOLD_KEEP_COPIES")
        with self.assertRaises(InvalidKeepCopiesError):
            parse_gold_keep_copies(-1)

    def test_non_integer_rejected(self) -> None:
        with self.assertRaises(InvalidKeepCopiesError) as ctx:
            parse_gold_keep_copies("x")
        self.assertEqual(str(ctx.exception), "invalid GOLD_KEEP_COPIES")

    def test_empty_rejected(self) -> None:
        with self.assertRaises(InvalidKeepCopiesError) as ctx:
            parse_gold_keep_copies("")
        self.assertEqual(str(ctx.exception), "invalid GOLD_KEEP_COPIES")

        with self.assertRaises(InvalidKeepCopiesError) as ctx:
            parse_gold_keep_copies("   ")
        self.assertEqual(str(ctx.exception), "invalid GOLD_KEEP_COPIES")

        with self.assertRaises(InvalidKeepCopiesError) as ctx:
            parse_gold_keep_copies(None)
        self.assertEqual(str(ctx.exception), "invalid GOLD_KEEP_COPIES")

    def test_config_from_env_defaults(self) -> None:
        with mock.patch.dict(
            "os.environ",
            {
                # `SEC-37`: required, no `rustfsadmin` fallback.
                "CONNECTOR_S3_ACCESS_KEY": "test-access-key",
                "CONNECTOR_S3_SECRET_KEY": "test-secret-key",
            },
            clear=True,
        ):
            cfg = GoldExportConfig.from_env()
            self.assertEqual(cfg.gold_keep_copies, "7")
            self.assertEqual(cfg.gold_export_token_file, "/tokens/gold-export.jwt")
            self.assertEqual(parse_gold_keep_copies(cfg.gold_keep_copies), 7)

    def test_config_from_env_custom(self) -> None:
        with mock.patch.dict(
            "os.environ",
            {
                "GOLD_KEEP_COPIES": "14",
                "LAKEKEEPER_GOLD_EXPORT_TOKEN_FILE": "/custom/path/gold.jwt",
                # `SEC-37`: required, no `rustfsadmin` fallback.
                "CONNECTOR_S3_ACCESS_KEY": "test-access-key",
                "CONNECTOR_S3_SECRET_KEY": "test-secret-key",
            },
            clear=True,
        ):
            cfg = GoldExportConfig.from_env()
            self.assertEqual(cfg.gold_keep_copies, "14")
            self.assertEqual(cfg.gold_export_token_file, "/custom/path/gold.jwt")
            self.assertEqual(parse_gold_keep_copies(cfg.gold_keep_copies), 14)




class GoldOrphanMinAgeParsingTests(unittest.TestCase):
    """DATA-2 review BLOCKER 1: parse GOLD_ORPHAN_MIN_AGE_SECONDS setting as integer >= 0.
    Values 3600, 0 parse successfully; -1, x, empty, None fail with
    fixed reason 'invalid GOLD_ORPHAN_MIN_AGE_SECONDS'.
    """

    def test_parses_default_3600(self) -> None:
        self.assertEqual(parse_gold_orphan_min_age_seconds("3600"), 3600)
        self.assertEqual(parse_gold_orphan_min_age_seconds(3600), 3600)

    def test_parses_zero(self) -> None:
        self.assertEqual(parse_gold_orphan_min_age_seconds("0"), 0)
        self.assertEqual(parse_gold_orphan_min_age_seconds(0), 0)

    def test_negative_rejected(self) -> None:
        with self.assertRaises(InvalidOrphanMinAgeError) as ctx:
            parse_gold_orphan_min_age_seconds("-1")
        self.assertEqual(str(ctx.exception), "invalid GOLD_ORPHAN_MIN_AGE_SECONDS")
        with self.assertRaises(InvalidOrphanMinAgeError):
            parse_gold_orphan_min_age_seconds(-1)

    def test_non_integer_rejected(self) -> None:
        with self.assertRaises(InvalidOrphanMinAgeError) as ctx:
            parse_gold_orphan_min_age_seconds("x")
        self.assertEqual(str(ctx.exception), "invalid GOLD_ORPHAN_MIN_AGE_SECONDS")

    def test_empty_rejected(self) -> None:
        with self.assertRaises(InvalidOrphanMinAgeError) as ctx:
            parse_gold_orphan_min_age_seconds("")
        self.assertEqual(str(ctx.exception), "invalid GOLD_ORPHAN_MIN_AGE_SECONDS")

        with self.assertRaises(InvalidOrphanMinAgeError) as ctx:
            parse_gold_orphan_min_age_seconds("   ")
        self.assertEqual(str(ctx.exception), "invalid GOLD_ORPHAN_MIN_AGE_SECONDS")

        with self.assertRaises(InvalidOrphanMinAgeError) as ctx:
            parse_gold_orphan_min_age_seconds(None)
        self.assertEqual(str(ctx.exception), "invalid GOLD_ORPHAN_MIN_AGE_SECONDS")

    def test_config_from_env_defaults(self) -> None:
        with mock.patch.dict(
            "os.environ",
            {
                # `SEC-37`: required, no `rustfsadmin` fallback.
                "CONNECTOR_S3_ACCESS_KEY": "test-access-key",
                "CONNECTOR_S3_SECRET_KEY": "test-secret-key",
            },
            clear=True,
        ):
            cfg = GoldExportConfig.from_env()
            self.assertEqual(cfg.gold_orphan_min_age_seconds, "3600")
            self.assertEqual(parse_gold_orphan_min_age_seconds(cfg.gold_orphan_min_age_seconds), 3600)

    def test_config_from_env_custom(self) -> None:
        with mock.patch.dict(
            "os.environ",
            {
                "GOLD_ORPHAN_MIN_AGE_SECONDS": "0",
                # `SEC-37`: required, no `rustfsadmin` fallback.
                "CONNECTOR_S3_ACCESS_KEY": "test-access-key",
                "CONNECTOR_S3_SECRET_KEY": "test-secret-key",
            },
            clear=True,
        ):
            cfg = GoldExportConfig.from_env()
            self.assertEqual(cfg.gold_orphan_min_age_seconds, "0")
            self.assertEqual(parse_gold_orphan_min_age_seconds(cfg.gold_orphan_min_age_seconds), 0)

class GoldTrimOpTests(unittest.TestCase):
    """DATA-2 T3: unit tests for trim_gold_mart (no network; PyIceberg and ClickHouse mocked).
    - 9 copies keep 7
    - 7 copies delete nothing and record nothing_to_trim
    - a delete failure records failed with a fixed reason and leaves export result untouched
    - a skipped export does not trim
    """

    def _make_arrow_table(self, timestamps: list[Any]):
        import pyarrow as pa
        return pa.Table.from_arrays([pa.array(timestamps)], names=["_exported_at"])

    def test_nine_copies_keep_seven(self) -> None:
        import datetime
        from unittest.mock import MagicMock, patch

        timestamps = [
            datetime.datetime(2026, 10, 14, 10, i, 0, tzinfo=datetime.timezone.utc)
            for i in range(1, 10)
        ]
        arrow_table = self._make_arrow_table(timestamps)
        # timestamps descending: 9, 8, 7, 6, 5, 4, 3, 2, 1
        # 7th newest is 3: datetime(2026, 10, 14, 10, 3, 0)
        cutoff = timestamps[2]  # index 2 in ascending list is the 3rd oldest / 7th newest

        mock_table = MagicMock()
        mock_table.scan.return_value.to_arrow.return_value = arrow_table
        snapshots = [MagicMock(snapshot_id=i) for i in range(1, 10)]
        mock_table.snapshots.return_value = snapshots
        mock_table.current_snapshot.return_value = snapshots[-1]  # snapshot 9

        mock_catalog = MagicMock()
        mock_catalog.load_table.return_value = mock_table

        cfg = _cfg()
        export_result = {"rowsExported": 42}
        ctx = build_op_context()

        with patch("dispar_orchestrate.gold_export.GoldExportConfig.from_env", return_value=cfg), \
             patch("dispar_orchestrate.gold_export.load_gold_catalog", return_value=mock_catalog), \
             patch("dispar_orchestrate.maintenance.ensure_catalog_database") as mock_ensure_db, \
             patch("dispar_orchestrate.maintenance.run_remove_orphan_files", return_value={"deleted_data_files_count": 2}) as mock_orphan, \
             patch("dispar_orchestrate.gold_export.record_gold_trim_run") as mock_record:
            res = gold_export.trim_gold_mart(ctx, "sales_mart", export_result)

        self.assertEqual(res, {"rowsExported": 42})
        mock_table.delete.assert_called_once()
        del_arg = mock_table.delete.call_args[0][0]
        self.assertEqual(del_arg.term.name, "_exported_at")
        self.assertEqual(del_arg.literal.value, int(cutoff.timestamp() * 1_000_000))

        mock_table.maintenance.expire_snapshots.return_value.by_ids.assert_called_once()
        expired_ids = mock_table.maintenance.expire_snapshots.return_value.by_ids.call_args[0][0]
        self.assertEqual(len(expired_ids), 8)
        self.assertNotIn(9, expired_ids)

        mock_orphan.assert_called_once_with(
            cfg, "gold.sales_mart", dry_run=False, catalog_db="icecat_gold_export", older_than_seconds=3600
        )
        mock_record.assert_called_once()
        kwargs = mock_record.call_args.kwargs
        self.assertEqual(kwargs["mart"], "sales_mart")
        self.assertEqual(kwargs["status"], "success")
        self.assertEqual(kwargs["copies_kept"], 7)
        self.assertEqual(kwargs["oldest_kept_exported_at"], cutoff)
        self.assertEqual(kwargs["copies_removed"], 2)
        self.assertEqual(kwargs["snapshots_expired"], 8)
        self.assertEqual(kwargs["files_removed"], 2)
        self.assertIsNone(kwargs["reason"])

    def test_seven_copies_delete_nothing_and_record_nothing_to_trim(self) -> None:
        import datetime
        from unittest.mock import MagicMock, patch

        timestamps = [
            datetime.datetime(2026, 10, 14, 10, i, 0, tzinfo=datetime.timezone.utc)
            for i in range(1, 8)
        ]
        arrow_table = self._make_arrow_table(timestamps)

        mock_table = MagicMock()
        mock_table.scan.return_value.to_arrow.return_value = arrow_table

        mock_catalog = MagicMock()
        mock_catalog.load_table.return_value = mock_table

        cfg = _cfg()
        export_result = {"rowsExported": 10}
        ctx = build_op_context()

        with patch("dispar_orchestrate.gold_export.GoldExportConfig.from_env", return_value=cfg), \
             patch("dispar_orchestrate.gold_export.load_gold_catalog", return_value=mock_catalog), \
             patch("dispar_orchestrate.maintenance.run_remove_orphan_files") as mock_orphan, \
             patch("dispar_orchestrate.gold_export.record_gold_trim_run") as mock_record:
            res = gold_export.trim_gold_mart(ctx, "sales_mart", export_result)

        self.assertEqual(res, {"rowsExported": 10})
        mock_table.delete.assert_not_called()
        mock_table.maintenance.expire_snapshots.assert_not_called()
        mock_orphan.assert_not_called()

        mock_record.assert_called_once()
        kwargs = mock_record.call_args.kwargs
        self.assertEqual(kwargs["mart"], "sales_mart")
        self.assertEqual(kwargs["status"], "nothing_to_trim")
        self.assertEqual(kwargs["copies_kept"], 7)
        self.assertEqual(kwargs["copies_removed"], 0)
        self.assertEqual(kwargs["snapshots_expired"], 0)
        self.assertEqual(kwargs["files_removed"], 0)
        self.assertEqual(kwargs["reason"], "at_or_below_keep_copies")

    def test_delete_failure_records_failed_with_fixed_reason_and_leaves_export_untouched(self) -> None:
        import datetime
        from unittest.mock import MagicMock, patch

        timestamps = [
            datetime.datetime(2026, 10, 14, 10, i, 0, tzinfo=datetime.timezone.utc)
            for i in range(1, 10)
        ]
        arrow_table = self._make_arrow_table(timestamps)

        mock_table = MagicMock()
        mock_table.scan.return_value.to_arrow.return_value = arrow_table
        mock_table.delete.side_effect = RuntimeError("disk failure")

        mock_catalog = MagicMock()
        mock_catalog.load_table.return_value = mock_table

        cfg = _cfg()
        export_result = {"rowsExported": 10}
        ctx = build_op_context()

        with patch("dispar_orchestrate.gold_export.GoldExportConfig.from_env", return_value=cfg), \
             patch("dispar_orchestrate.gold_export.load_gold_catalog", return_value=mock_catalog), \
             patch("dispar_orchestrate.gold_export.record_gold_trim_run") as mock_record:
            res = gold_export.trim_gold_mart(ctx, "sales_mart", export_result)

        # Untouched export result
        self.assertEqual(res, {"rowsExported": 10})
        mock_record.assert_called_once()
        kwargs = mock_record.call_args.kwargs
        self.assertEqual(kwargs["mart"], "sales_mart")
        self.assertEqual(kwargs["status"], "failed")
        self.assertEqual(kwargs["reason"], "delete_failed")

    def test_commit_conflict_records_commit_conflict_reason(self) -> None:
        import datetime
        from unittest.mock import MagicMock, patch
        from pyiceberg.exceptions import CommitFailedException

        timestamps = [
            datetime.datetime(2026, 10, 14, 10, i, 0, tzinfo=datetime.timezone.utc)
            for i in range(1, 10)
        ]
        arrow_table = self._make_arrow_table(timestamps)

        mock_table = MagicMock()
        mock_table.scan.return_value.to_arrow.return_value = arrow_table
        mock_table.delete.side_effect = CommitFailedException("HTTP 409 conflict")

        mock_catalog = MagicMock()
        mock_catalog.load_table.return_value = mock_table

        cfg = _cfg()
        ctx = build_op_context()

        with patch("dispar_orchestrate.gold_export.GoldExportConfig.from_env", return_value=cfg), \
             patch("dispar_orchestrate.gold_export.load_gold_catalog", return_value=mock_catalog), \
             patch("dispar_orchestrate.gold_export.record_gold_trim_run") as mock_record:
            res = gold_export.trim_gold_mart(ctx, "sales_mart", {"rowsExported": 10})

        self.assertEqual(res, {"rowsExported": 10})
        mock_record.assert_called_once()
        kwargs = mock_record.call_args.kwargs
        self.assertEqual(kwargs["status"], "failed")
        self.assertEqual(kwargs["reason"], "commit_conflict")

    def test_skipped_export_does_not_trim(self) -> None:
        from unittest.mock import patch

        ctx = build_op_context()
        export_result = {"skipped": True, "reason": "unchanged"}

        with patch("dispar_orchestrate.gold_export.load_gold_catalog") as mock_catalog, \
             patch("dispar_orchestrate.gold_export.record_gold_trim_run") as mock_record:
            res = gold_export.trim_gold_mart(ctx, "sales_mart", export_result)

        self.assertEqual(res, {"skipped": True, "reason": "unchanged"})
        mock_catalog.assert_not_called()
        mock_record.assert_not_called()

    def test_invalid_keep_copies_records_failed(self) -> None:
        from unittest.mock import MagicMock, patch

        cfg = mock.MagicMock()
        cfg.gold_keep_copies = "0"
        ctx = build_op_context()

        with patch("dispar_orchestrate.gold_export.GoldExportConfig.from_env", return_value=cfg), \
             patch("dispar_orchestrate.gold_export.load_gold_catalog") as mock_catalog, \
             patch("dispar_orchestrate.gold_export.record_gold_trim_run") as mock_record:
            res = gold_export.trim_gold_mart(ctx, "sales_mart", {"rowsExported": 10})

        self.assertEqual(res, {"rowsExported": 10})
        mock_catalog.assert_not_called()
        mock_record.assert_called_once()
        kwargs = mock_record.call_args.kwargs
        self.assertEqual(kwargs["status"], "failed")
        self.assertEqual(kwargs["reason"], "invalid GOLD_KEEP_COPIES")



    def test_invalid_orphan_min_age_records_failed(self) -> None:
        from unittest.mock import MagicMock, patch

        cfg = mock.MagicMock()
        cfg.gold_keep_copies = "7"
        cfg.gold_orphan_min_age_seconds = "-1"
        ctx = build_op_context()

        with patch("dispar_orchestrate.gold_export.GoldExportConfig.from_env", return_value=cfg), \
             patch("dispar_orchestrate.gold_export.load_gold_catalog") as mock_catalog, \
             patch("dispar_orchestrate.gold_export.record_gold_trim_run") as mock_record:
            res = gold_export.trim_gold_mart(ctx, "sales_mart", {"rowsExported": 10})

        self.assertEqual(res, {"rowsExported": 10})
        mock_catalog.assert_not_called()
        mock_record.assert_called_once()
        kwargs = mock_record.call_args.kwargs
        self.assertEqual(kwargs["status"], "failed")
        self.assertEqual(kwargs["reason"], "invalid GOLD_ORPHAN_MIN_AGE_SECONDS")


class GoldTrimSharedCleanupTests(unittest.TestCase):
    """DATA-6 T3: the trim's two cleanup steps, extracted into shared
    helpers the latest-copy op reuses (D11). One test per helper, with
    fakes: what ids the expiry covers, and that the orphan-file age the
    caller computed is the age the verb receives (DATA-2 review BLOCKER 1
    — the trim's own test above already proves the whole path)."""

    def test_expire_all_but_current_snapshot_expires_every_id_but_the_current_one(self) -> None:
        from unittest.mock import MagicMock

        table = MagicMock()
        snapshots = [MagicMock(snapshot_id=i) for i in (101, 102, 103)]
        table.snapshots.return_value = snapshots
        table.current_snapshot.return_value = snapshots[2]

        expired = gold_export.expire_all_but_current_snapshot(table)

        self.assertEqual(expired, 2)
        table.maintenance.expire_snapshots.return_value.by_ids.assert_called_once_with([101, 102])

    def test_expire_all_but_current_snapshot_skips_the_commit_when_current_is_the_only_one(self) -> None:
        from unittest.mock import MagicMock

        table = MagicMock()
        snapshots = [MagicMock(snapshot_id=7)]
        table.snapshots.return_value = snapshots
        table.current_snapshot.return_value = snapshots[0]

        expired = gold_export.expire_all_but_current_snapshot(table)

        self.assertEqual(expired, 0)
        table.maintenance.expire_snapshots.assert_not_called()

    def test_remove_gold_orphan_files_passes_the_age_through_and_counts_data_files(self) -> None:
        from unittest.mock import patch

        cfg = _cfg()
        with patch("dispar_orchestrate.maintenance.ensure_catalog_database") as mock_ensure_db, \
             patch(
                 "dispar_orchestrate.maintenance.run_remove_orphan_files",
                 return_value={"deleted_data_files_count": 3},
             ) as mock_orphan:
            removed = gold_export.remove_gold_orphan_files(cfg, "gold.sales_mart", 0)

        self.assertEqual(removed, 3)
        mock_ensure_db.assert_called_once_with(cfg, db_name="icecat_gold_export")
        mock_orphan.assert_called_once_with(
            cfg, "gold.sales_mart", dry_run=False, catalog_db="icecat_gold_export",
            older_than_seconds=0,
        )


class GoldZoneSchedulingTests(unittest.TestCase):
    """DATA-65: Silver and Gold publications of the same bare mart name
    are two schedules, two step keys, two API calls and two histories."""

    def _publications_response(self, publications: list[dict]) -> mock.Mock:
        response = mock.Mock(spec=requests.Response)
        response.raise_for_status.return_value = None
        response.json.return_value = {"publications": publications}
        return response

    def test_both_zones_of_the_same_bare_mart_are_kept(self) -> None:
        response = self._publications_response(
            [{"mart": "orders", "zone": "silver"}, {"mart": "orders", "zone": "gold"}]
        )
        with mock.patch.object(gold_export.requests, "get", return_value=response):
            marts = gold_export._enabled_publication_marts(_cfg())
        self.assertEqual(list(marts), ["orders", "orders"])
        self.assertEqual(
            [(t.mart, t.zone) for t in marts.targets],
            [("orders", gold_export.ZONE_SILVER), ("orders", gold_export.ZONE_GOLD)],
        )

    def test_a_pre_data65_publication_defaults_to_gold(self) -> None:
        response = self._publications_response([{"mart": "orders"}])
        with mock.patch.object(gold_export.requests, "get", return_value=response):
            marts = gold_export._enabled_publication_marts(_cfg())
        self.assertEqual([t.zone for t in marts.targets], [gold_export.ZONE_GOLD])

    def test_an_unknown_publication_zone_is_a_non_retryable_failure(self) -> None:
        response = self._publications_response(
            [{"mart": "orders", "zone": "bronze"}]
        )
        with mock.patch.object(gold_export.requests, "get", return_value=response):
            with self.assertRaises(gold_export.Failure) as raised:
                gold_export._enabled_publication_marts(_cfg())
        self.assertFalse(raised.exception.allow_retries)

    def test_silver_export_posts_the_zone_param_and_gold_does_not(self) -> None:
        response = mock.Mock(spec=requests.Response)
        response.raise_for_status.return_value = None
        response.json.return_value = {"rowsExported": 1}
        with mock.patch.object(gold_export.requests, "post", return_value=response) as post:
            gold_export.export_one_mart(_cfg(), "orders", "silver")
        self.assertEqual(
            post.call_args.kwargs["params"], {"ifChanged": "true", "zone": "silver"}
        )
        with mock.patch.object(gold_export.requests, "post", return_value=response) as post:
            gold_export.export_one_mart(_cfg(), "orders")
        self.assertEqual(post.call_args.kwargs["params"], {"ifChanged": "true"})

    def test_console_publications_get_no_mapped_step_at_all(self) -> None:
        """`DATA-66` D9 replaced the old per-zone union: a Silver or Gold
        table switched on in the console follows its sync mode, so the
        nightly job exports neither. Before DATA-66 this test asserted the
        two mapped steps; the behavior it pinned is gone by decision
        (feature page decision 12), and `test_both_zones_of_the_same_bare_
        mart_are_kept` still pins that the two zones are read as distinct
        publications."""
        from dispar_orchestrate import gold_export

        cfg = mock.Mock(marts=[], ch=None)
        publications = gold_export.PublicationMarts(
            ["orders", "orders"],
            [
                gold_export.MartExportTarget("orders", "silver"),
                gold_export.MartExportTarget("orders", "gold"),
            ],
        )
        with mock.patch.object(gold_export.GoldExportConfig, "from_env", return_value=cfg), \
                mock.patch.object(gold_export, "_enabled_publication_marts", return_value=publications), \
                mock.patch.object(gold_export, "export_one_mart") as mocked_export, \
                mock.patch.object(gold_export, "record_maintenance_run"):
            result = gold_export_job.execute_in_process(raise_on_error=False)

        self.assertTrue(result.success)
        step_keys = {e.step_key for e in result.all_events if e.event_type_value == "STEP_SUCCESS"}
        self.assertEqual(
            {key for key in step_keys if key.startswith("export_gold_mart[")}, set()
        )
        mocked_export.assert_not_called()

    def test_a_silver_trim_targets_the_silver_namespace(self) -> None:
        from unittest.mock import MagicMock

        cfg = _cfg()
        mock_table = MagicMock()
        mock_table.scan.return_value.to_arrow.return_value = None
        mock_table.scan.return_value.to_arrow.side_effect = None
        mock_catalog = MagicMock()
        mock_catalog.load_table.return_value = mock_table

        # A zero-row table short-circuits the trim after the catalog load,
        # so no PyIceberg mutation is needed to prove the namespace choice.
        import pyarrow as pa

        mock_table.scan.return_value.to_arrow.side_effect = None
        mock_table.scan.return_value.to_arrow.return_value = pa.Table.from_arrays(
            [pa.array([], type=pa.timestamp("us"))], names=["_exported_at"]
        )
        with mock.patch.object(gold_export, "load_gold_catalog", return_value=mock_catalog), \
                mock.patch.object(gold_export, "record_gold_trim_run") as mocked_record:
            result = gold_export.run_trim_for_mart(cfg, "orders", zone="silver")

        self.assertEqual(result["status"], "nothing_to_trim")
        mock_catalog.load_table.assert_called_once_with("silver.orders")
        self.assertEqual(mocked_record.call_args.kwargs["zone"], "silver")
        self.assertEqual(mocked_record.call_args.kwargs["mart"], "orders")


if __name__ == "__main__":
    unittest.main()
