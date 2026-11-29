"""Unit tests for the Copilot eval harness (`ai_eval.py`).

No network: every test calls pure functions or a fake session. The seams are
the functions the harness runs in order: `run_case` (one case, its turns, its
setup and its cleanup), `run_setup` (the objects a case makes), `pass_rule`
and `verdict` (how runs become a case and a set), `confirm_body` (the request
the console sends), `cleanup_plan` (what the `finally` deletes),
`expect_state_problems` (the state check), `looks_indonesian` (which language
an answer is in), and `main` (the exit codes).

The 28 existing cases must score as they did before the dashboard features:
`test_existing_cases_rescore_to_the_numbers_recorded_before` replays a saved
run (`fixtures/existing_cases_saved.json`) through `--rescore`'s path and
compares every score with the values the code printed before the change
(`fixtures/existing_cases_expected.json`).
"""

from __future__ import annotations

import io
import json
import re
import sys
import tempfile
import unittest
from pathlib import Path
from typing import Any
from unittest import mock

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import ai_eval as m  # noqa: E402

FIXTURES = HERE / "fixtures"


def make_cfg() -> m.Config:
    return m.Config(
        api_url="http://api.test",
        ch_url="http://ch.test",
        ch_user="u",
        ch_password="",
        email="e@example.com",
        password="p",
        timeout_s=5,
    )


AI16_IDS = (
    "ai16_connect_postgres_and_load_orders",
    "ai16_add_customers_table_to_connector",
    "ai16_why_did_the_last_load_fail",
)


def ai16_case(case_id: str) -> dict[str, Any]:
    cases = {c["id"]: c for c in json.loads((HERE / "dashboard_cases.json").read_text())}
    return cases[case_id]


class FakeResponse:
    def __init__(self, status: int = 200, body: Any = None) -> None:
        self.status_code = status
        self._body = body if body is not None else {}

    def json(self) -> Any:
        return self._body

    def raise_for_status(self) -> None:
        if self.status_code >= 400:
            raise m.requests.HTTPError(f"HTTP {self.status_code}")


class FakeSession:
    """Records every call; answers from a script keyed by (method, path).

    A list of replies answers in order and stays on its last reply, the
    way a single scripted reply repeats.
    """

    def __init__(self, replies: dict[tuple[str, str], Any] | None = None) -> None:
        self.replies = replies or {}
        self.calls: list[tuple[str, str, Any]] = []

    def _answer(self, method: str, url: str, body: Any) -> FakeResponse:
        path = url.split("http://api.test", 1)[-1].split("?", 1)[0]
        key = (method, path)
        self.calls.append((method, url, body))
        reply = self.replies.get(key)
        if isinstance(reply, list):
            reply = reply.pop(0) if len(reply) > 1 else (reply[0] if reply else None)
        if isinstance(reply, FakeResponse):
            return reply
        return FakeResponse(200, reply if reply is not None else {"ok": True})

    def request(self, method: str, url: str, json: Any = None, **_: Any) -> FakeResponse:
        return self._answer(method.upper(), url, json)

    def get(self, url: str, **_: Any) -> FakeResponse:
        return self._answer("GET", url, None)

    def post(self, url: str, json: Any = None, **_: Any) -> FakeResponse:
        return self._answer("POST", url, json)

    def delete(self, url: str, **_: Any) -> FakeResponse:
        return self._answer("DELETE", url, None)


def confirm_reply(tool: str, result: dict[str, Any], outcome: str = "executed", status: int = 200) -> dict[str, Any]:
    """What `send_confirm` returns: the `POST /api/ai/tool` reply
    `{tool, outcome, result}` with the HTTP status added as `_status`."""
    return {"tool": tool, "outcome": outcome, "result": result, "_status": status}


# ── pass rule and set verdict ─────────────────────────────────────────────


class PassRuleTests(unittest.TestCase):
    def test_two_of_three_runs_pass_the_case(self) -> None:
        runs = [{"problems": [], "missing": []}, {"problems": ["x"], "missing": []}, {"problems": [], "missing": []}]
        case = m.case_verdict("c", runs, need=2)
        self.assertTrue(case["passed"])

    def test_one_of_three_runs_fails_the_case(self) -> None:
        runs = [{"problems": [], "missing": []}, {"problems": [], "missing": ["fact=1"]}, {"problems": ["x"], "missing": []}]
        case = m.case_verdict("c", runs, need=2)
        self.assertFalse(case["passed"])

    def test_a_run_passes_with_no_missing_and_no_problems(self) -> None:
        self.assertTrue(m.run_passed({"missing": [], "problems": []}))
        self.assertFalse(m.run_passed({"missing": ["a"], "problems": []}))
        self.assertFalse(m.run_passed({"missing": [], "problems": ["p"]}))

    def test_a_single_plain_run_is_one_run_and_passes_on_its_own(self) -> None:
        case = m.case_verdict("c", [{"problems": [], "missing": []}], need=1)
        self.assertTrue(case["passed"])
        self.assertEqual(len(case["runs"]), 1)


class SetVerdictTests(unittest.TestCase):
    def cases(self, passed: int, total: int) -> list[dict[str, Any]]:
        return [{"id": f"c{i}", "passed": i < passed} for i in range(total)]

    def test_the_set_passes_at_exactly_ninety_percent(self) -> None:
        verdict = m.set_verdict(self.cases(passed=9, total=10), baseline=None)
        self.assertTrue(verdict["pass"])
        self.assertEqual(verdict["passed"], 9)

    def test_the_set_fails_just_below_ninety_percent(self) -> None:
        verdict = m.set_verdict(self.cases(passed=8, total=9), baseline=None)
        self.assertFalse(verdict["pass"])

    def test_thirty_cases_pass_at_twenty_seven(self) -> None:
        self.assertTrue(m.set_verdict(self.cases(27, 30), baseline=None)["pass"])
        self.assertFalse(m.set_verdict(self.cases(26, 30), baseline=None)["pass"])

    def test_a_case_that_passed_in_the_baseline_and_fails_now_is_a_regression(self) -> None:
        # c0 passed in the baseline and fails now: a regression. The rest pass.
        cases = [{"id": "c0", "passed": False}] + [{"id": f"c{i}", "passed": True} for i in range(1, 10)]
        baseline = {"c0": True}
        verdict = m.set_verdict(cases, baseline=baseline)
        self.assertEqual(verdict["regressed"], ["c0"])
        self.assertFalse(verdict["pass"])

    def test_a_regression_fails_the_set_even_above_ninety_percent(self) -> None:
        cases = [{"id": f"c{i}", "passed": True} for i in range(20)]
        cases[3]["passed"] = False
        baseline = {"c3": True}
        verdict = m.set_verdict(cases, baseline=baseline)
        # 19 of 20 is 95%, above the bar, yet the set fails.
        self.assertGreaterEqual(verdict["passed"] / verdict["total"], 0.9)
        self.assertEqual(verdict["regressed"], ["c3"])
        self.assertFalse(verdict["pass"])

    def test_a_new_case_that_fails_is_not_a_regression(self) -> None:
        cases = [{"id": f"c{i}", "passed": True} for i in range(10)]
        cases.append({"id": "new", "passed": False})
        baseline = {f"c{i}": True for i in range(10)}
        verdict = m.set_verdict(cases, baseline=baseline)
        self.assertEqual(verdict["regressed"], [])
        self.assertTrue(verdict["pass"])

    def test_no_regression_when_the_baseline_case_still_passes(self) -> None:
        verdict = m.set_verdict(self.cases(10, 10), baseline={"c0": True})
        self.assertEqual(verdict["regressed"], [])
        self.assertTrue(verdict["pass"])

    def test_a_case_that_failed_in_the_baseline_is_not_a_regression_when_it_still_fails(self) -> None:
        cases = self.cases(10, 11)
        verdict = m.set_verdict(cases, baseline={"c10": False})
        self.assertEqual(verdict["regressed"], [])

    def test_the_summary_line_names_the_failed_and_regressed_cases(self) -> None:
        # a passed in the baseline and fails now; b fails and is new.
        cases = [{"id": "a", "passed": False}, {"id": "b", "passed": False}, {"id": "c", "passed": True}]
        line = m.summary_line(m.set_verdict(cases, baseline={"a": True}))
        self.assertTrue(line.startswith("FAIL"))
        self.assertIn("regressions: a", line)
        self.assertIn("failed: a, b", line)

    def test_the_summary_line_for_a_pass_says_no_regressions(self) -> None:
        cases = [{"id": f"c{i}", "passed": True} for i in range(10)]
        line = m.summary_line(m.set_verdict(cases, baseline=None))
        self.assertEqual(line, "PASS 10/10 (100%), regressions: none")


# ── confirm request, built as use-copilot.ts builds it ─────────────────────


class ConfirmBodyTests(unittest.TestCase):
    def test_the_title_is_copied_from_caption_when_missing(self) -> None:
        pending = {"tool": "create_chart", "args": {"kind": "bar", "caption": "Events per year"}}
        body = m.confirm_body(pending, mode="build", session_id=None)
        self.assertEqual(body["args"]["title"], "Events per year")

    def test_the_title_is_copied_from_name_then_text(self) -> None:
        by_name = m.confirm_body({"tool": "create_board", "args": {"name": "Sales"}}, "build", None)
        self.assertEqual(by_name["args"]["title"], "Sales")
        by_text = m.confirm_body({"tool": "create_chart", "args": {"text": "Note"}}, "build", None)
        self.assertEqual(by_text["args"]["title"], "Note")

    def test_an_existing_title_is_not_overwritten(self) -> None:
        pending = {"tool": "create_chart", "args": {"title": "Kept", "caption": "Other"}}
        body = m.confirm_body(pending, "build", None)
        self.assertEqual(body["args"]["title"], "Kept")

    def test_a_falsy_title_is_replaced_by_caption(self) -> None:
        # The console tests `!rawArgs.title`, so an empty title counts as missing.
        pending = {"tool": "create_chart", "args": {"title": "", "caption": "C"}}
        self.assertEqual(m.confirm_body(pending, "build", None)["args"]["title"], "C")

    def test_no_title_is_invented_when_there_is_no_source_for_one(self) -> None:
        body = m.confirm_body({"tool": "delete_chart", "args": {"id": "c1"}}, "build", None)
        self.assertNotIn("title", body["args"])

    def test_confirmed_true_is_always_sent(self) -> None:
        body = m.confirm_body({"tool": "create_chart", "args": {"kind": "bar"}}, "build", None)
        self.assertIs(body["args"]["confirmed"], True)

    def test_the_request_carries_tool_mode_and_session(self) -> None:
        body = m.confirm_body({"tool": "create_chart", "args": {}}, "ask", "ses1")
        self.assertEqual(body["tool"], "create_chart")
        self.assertEqual(body["mode"], "ask")
        self.assertEqual(body["sessionId"], "ses1")

    def test_session_id_is_null_when_absent(self) -> None:
        body = m.confirm_body({"tool": "create_chart", "args": {}}, "build", None)
        self.assertIsNone(body["sessionId"])

    def test_the_arguments_of_the_pending_call_are_not_mutated(self) -> None:
        args = {"caption": "C"}
        m.confirm_body({"tool": "create_chart", "args": args}, "build", None)
        self.assertEqual(args, {"caption": "C"})

    def test_the_tool_and_args_come_from_the_trace_result(self) -> None:
        # use-copilot.ts:380-382: pending = step.result; tool = pending.tool.
        step = {"tool": "create_chart", "args": {"x": 1}, "result": {"needs_confirmation": True, "tool": "update_chart", "args": {"id": "c9", "title": "T"}}}
        self.assertEqual(m.pending_of(step), {"tool": "update_chart", "args": {"id": "c9", "title": "T"}})

    def test_a_step_without_a_result_uses_its_own_tool_and_args(self) -> None:
        step = {"tool": "create_chart", "args": {"x": 1}}
        self.assertEqual(m.pending_of(step), {"tool": "create_chart", "args": {"x": 1}})


class ConfirmRunTests(unittest.TestCase):
    def test_confirm_posts_to_the_tool_route_and_records_the_response(self) -> None:
        cfg = make_cfg()
        session = FakeSession({("POST", "/api/ai/tool"): {"tool": "create_chart", "outcome": "executed", "result": {"created": True, "id": "c77"}}})
        step = {"tool": "create_chart", "args": {}, "result": {"needs_confirmation": True, "tool": "create_chart", "args": {"caption": "E"}}}
        response = m.send_confirm(cfg, session, step, mode="build", session_id=None)
        self.assertEqual(response["result"]["id"], "c77")
        method, url, body = session.calls[-1]
        self.assertEqual((method, url), ("POST", "http://api.test/api/ai/tool"))
        self.assertEqual(body["args"]["title"], "E")
        self.assertIs(body["args"]["confirmed"], True)


class ContinuationTests(unittest.TestCase):
    """The runner goes on after a confirmed draft, the way the console does.

    A request with two dependent writes could not finish: the first draft
    waited for its Confirm and the conversation stopped there. The model now
    ends such a turn with the steps that are left, and the console sends
    them back. The runner does the same, so the eval measures the product.
    """

    def scripted_ask(
        self, bodies: list[dict[str, Any]]
    ) -> tuple[Any, list[list[dict[str, str]]]]:
        """A fake `ask` that answers with the given bodies in order (the last
        one again when the script runs out) and records every request."""
        sent: list[list[dict[str, str]]] = []

        def fake_ask(
            _cfg: Any,
            _session: Any,
            _mode: str,
            messages: list[dict[str, str]],
            context: str | None = None,
        ) -> dict[str, Any]:
            sent.append([dict(message) for message in messages])
            return bodies[min(len(sent) - 1, len(bodies) - 1)]

        return fake_ask, sent

    def body_with_next_step(
        self, next_step: str | None = "add two charts", tools: list[str] | None = None
    ) -> dict[str, Any]:
        """A turn that drafted a tool call (waiting for a Confirm) and, when
        it says so, the steps the request still has. `tools` names every
        draft of the turn when there is more than one."""
        drafts = tools or ["create_chart"]
        body: dict[str, Any] = {
            "answer": "The chart draft is ready.",
            "_status": 200,
            "toolTrace": [
                {
                    "tool": tool,
                    "args": {"caption": "C"},
                    "result": {
                        "needs_confirmation": True,
                        "tool": tool,
                        "args": {"caption": "C"},
                    },
                }
                for tool in drafts
            ],
        }
        if next_step:
            body["nextStep"] = next_step
        return body

    def run_with(
        self,
        bodies: list[dict[str, Any]],
        confirm: dict[str, Any] | list[dict[str, Any]] | None = None,
    ) -> tuple[dict[str, Any], list[list[dict[str, str]]]]:
        """Run one case against the bodies; `confirm` scripts the replies the
        confirms get, one per drafted tool when it is a list."""
        if confirm is None:
            confirm = confirm_reply("create_chart", {"created": True, "id": "c1", "title": "Visitors"})
        replies = confirm if isinstance(confirm, list) else [confirm]
        cfg = make_cfg()
        session = FakeSession({("POST", "/api/ai/tool"): replies})
        fake_ask, sent = self.scripted_ask(bodies)
        case = {"id": "continues", "mode": "build", "confirm": True, "turns": ["Draw it."]}
        with mock.patch.object(m, "ask", side_effect=fake_ask):
            result = m.run_case(cfg, session, case)
        return result, sent

    def test_a_body_with_a_next_step_adds_one_turn(self) -> None:
        result, sent = self.run_with([self.body_with_next_step(), self.body_with_next_step(None)])

        self.assertEqual(result["problems"], [])
        self.assertEqual(len(sent), 2)
        self.assertEqual(
            sent[1][-1],
            {
                "role": "user",
                "content": 'Confirmed and saved: create_chart c1 "Visitors". Do not draft these again. Continue: add two charts',
            },
        )

    def test_two_confirmed_drafts_are_listed_in_one_continuation(self) -> None:
        # Both drafts the person confirmed are named, in the order of the
        # steps, so the model sees what exists and drafts nothing again.
        result, sent = self.run_with(
            [
                self.body_with_next_step(tools=["create_board", "update_chart"]),
                self.body_with_next_step(None),
            ],
            confirm=[
                confirm_reply("create_board", {"created": True, "id": "b1", "name": "Overview"}),
                confirm_reply("update_chart", {"updated": True, "id": "c1", "title": "Visitors"}),
            ],
        )

        self.assertEqual(result["problems"], [])
        self.assertEqual(
            sent[1][-1],
            {
                "role": "user",
                "content": 'Confirmed and saved: create_board b1 "Overview"; update_chart c1 "Visitors". Do not draft these again. Continue: add two charts',
            },
        )

    def test_a_result_without_an_id_or_a_title_names_only_the_tool(self) -> None:
        _result, sent = self.run_with(
            [self.body_with_next_step(), self.body_with_next_step(None)],
            confirm=confirm_reply("create_chart", {"created": True}),
        )

        self.assertEqual(
            sent[1][-1],
            {
                "role": "user",
                "content": "Confirmed and saved: create_chart. Do not draft these again. Continue: add two charts",
            },
        )

    def test_a_calculated_field_is_named_through_its_field(self) -> None:
        # A calculated field carries its name in `field`, not at the top of
        # the result; the item still names it.
        _result, sent = self.run_with(
            [
                self.body_with_next_step(tools=["create_calculated_field"]),
                self.body_with_next_step(None),
            ],
            confirm=confirm_reply(
                "create_calculated_field", {"ok": True, "id": "f1", "field": {"id": "f1", "name": "Roas"}}
            ),
        )

        self.assertEqual(
            sent[1][-1],
            {
                "role": "user",
                "content": 'Confirmed and saved: create_calculated_field f1 "Roas". Do not draft these again. Continue: add two charts',
            },
        )

    def test_a_body_without_a_next_step_adds_no_turn(self) -> None:
        _result, sent = self.run_with([self.body_with_next_step(None)])

        self.assertEqual(len(sent), 1)

    def test_the_cap_holds(self) -> None:
        # Every turn says it has steps left: the runner sends at most three
        # continuations after the scripted turn.
        _result, sent = self.run_with([self.body_with_next_step()])

        self.assertEqual(len(sent), 4)

    def test_a_confirm_that_failed_stops_the_chain(self) -> None:
        _result, sent = self.run_with(
            [self.body_with_next_step()],
            confirm=confirm_reply("create_chart", {"error": "no"}, outcome="failed"),
        )

        self.assertEqual(len(sent), 1)

    def run_after_confirm(self, chart_arg: str) -> dict[str, Any]:
        """The continuation calls `set_cache_rule` on the chart the confirm
        made; the case expects `{created:chart}` (`BI-41` T1)."""
        cfg = make_cfg()
        session = FakeSession({
            ("POST", "/api/ai/tool"): confirm_reply(
                "create_chart", {"created": True, "id": "c1", "title": "Visitors"}
            ),
        })
        drafted = self.body_with_next_step("make it always fresh")
        fresh = {
            "answer": "It is always fresh now.",
            "_status": 200,
            "toolTrace": [{
                "tool": "set_cache_rule",
                "args": {"chart": chart_arg, "rule": "fresh"},
                "ok": True,
                "result": {"updated": True},
            }],
        }
        fake_ask, _sent = self.scripted_ask([drafted, fresh])
        case = {
            "id": "new-chart-fresh",
            "mode": "build",
            "confirm": True,
            "turns": ["Draw it and make it always fresh."],
            "expect_tool": {
                "name": "set_cache_rule",
                "args_contains": {"chart": "{created:chart}", "rule": "fresh"},
            },
        }
        with mock.patch.object(m, "ask", side_effect=fake_ask):
            return m.run_case(cfg, session, case)

    def test_the_continuation_s_names_the_created_chart(self) -> None:
        result = self.run_after_confirm("c1")

        self.assertEqual(result["missing"], [])

    def test_another_chart_id_does_not_stand_in_for_the_created_one(self) -> None:
        result = self.run_after_confirm("c2")

        self.assertEqual(len(result["missing"]), 1)


# ── cleanup ───────────────────────────────────────────────────────────────


class CleanupPlanTests(unittest.TestCase):
    def test_the_plan_deletes_newest_first_by_kind(self) -> None:
        created = [
            {"kind": "board", "id": "b1"},
            {"kind": "chart", "id": "c1"},
            {"kind": "source", "id": "s1"},
            {"kind": "field", "id": "f1"},
            {"kind": "chart", "id": "c2"},
        ]
        order = [(s["kind"], s["id"]) for s in m.cleanup_plan(created)]
        # charts, then calculated fields, then SQL sources, then boards.
        self.assertEqual(order, [("chart", "c2"), ("chart", "c1"), ("field", "f1"), ("source", "s1"), ("board", "b1")])

    def test_a_metric_is_deleted_after_the_charts_that_use_it_and_before_its_source_and_fields(self) -> None:
        # A metric refuses its delete with 409 while a chart uses it, and a
        # metric on a SQL source must go before that source.
        created = [
            {"kind": "source", "id": "s1"},
            {"kind": "metric", "id": "m1"},
            {"kind": "field", "id": "f1"},
            {"kind": "chart", "id": "c1"},
        ]
        order = [s["kind"] for s in m.cleanup_plan(created)]
        self.assertEqual(order, ["chart", "metric", "field", "source"])

    def test_within_a_kind_the_last_created_is_deleted_first(self) -> None:
        created = [{"kind": "chart", "id": "c1"}, {"kind": "chart", "id": "c2"}, {"kind": "chart", "id": "c3"}]
        self.assertEqual([s["id"] for s in m.cleanup_plan(created)], ["c3", "c2", "c1"])

    def test_each_kind_uses_its_own_delete_route(self) -> None:
        self.assertEqual(m.DELETE_ROUTES["chart"], "/api/dashboard/specs")
        self.assertEqual(m.DELETE_ROUTES["field"], "/api/dashboard/calc-fields")
        self.assertEqual(m.DELETE_ROUTES["source"], "/api/dashboard/sources")
        self.assertEqual(m.DELETE_ROUTES["board"], "/api/dashboard/boards")
        self.assertEqual(m.DELETE_ROUTES["metric"], "/api/dashboard/metrics")

    def test_cleanup_deletes_what_the_run_created_and_nothing_else(self) -> None:
        cfg = make_cfg()
        session = FakeSession()
        created = [{"kind": "chart", "id": "c1"}, {"kind": "board", "id": "b1"}]
        problems = m.run_cleanup(cfg, session, created)
        self.assertEqual(problems, [])
        deleted = [(method, url) for method, url, _ in session.calls]
        self.assertEqual(
            deleted,
            [
                ("DELETE", "http://api.test/api/dashboard/specs?id=c1"),
                ("DELETE", "http://api.test/api/dashboard/boards?id=b1"),
            ],
        )

    def test_a_report_and_a_template_are_deleted_by_the_id_in_the_path(self) -> None:
        # BI-18 part D: their routes take the id in the path, not in `?id=`, and
        # a report goes before the charts it places, a template after the boards.
        cfg = make_cfg()
        session = FakeSession()
        created = [
            {"kind": "template", "id": "t1"},
            {"kind": "board", "id": "b1"},
            {"kind": "chart", "id": "c1"},
            {"kind": "report", "id": "r1"},
        ]
        self.assertEqual(m.run_cleanup(cfg, session, created), [])
        self.assertEqual(
            [url for _, url, _ in session.calls],
            [
                "http://api.test/api/dashboard/reports/r1",
                "http://api.test/api/dashboard/specs?id=c1",
                "http://api.test/api/dashboard/boards?id=b1",
                "http://api.test/api/dashboard/templates/t1",
            ],
        )

    def test_a_connector_is_deleted_by_the_id_in_the_path_after_the_resources_that_use_it(self) -> None:
        # AI-16: the ai16 setup creates a connector, so it must become a
        # cleanup object. `DELETE /api/connectors/{id}` names the id in the
        # path, like a report, and goes after the charts and other objects a
        # case may have made on it.
        cfg = make_cfg()
        self.assertEqual(m.kind_of_path("/api/connectors"), "connector")
        session = FakeSession({
            ("GET", "/api/auth/me"): {"id": "admin-1"},
            ("PUT", "/api/identity/users/admin-1/tenants/11111111-1111-4111-8111-000000000001"): {"ok": True},
            ("POST", "/api/connectors"): {"id": "cn-1"},
        })
        setup = ai16_case("ai16_connect_postgres_and_load_orders")["setup"]
        _, created = m.run_setup(cfg, session, setup)
        self.assertEqual(created, [{"kind": "connector", "id": "cn-1"}])

        session.calls.clear()
        created.append({"kind": "chart", "id": "c1"})
        self.assertEqual(m.run_cleanup(cfg, session, created), [])
        # Without `force=true` the delete dials the source to deprovision it,
        # and a source that does not resolve answers 409, so the cleanup
        # must send the force flag.
        self.assertEqual(
            [url for _, url, _ in session.calls],
            [
                "http://api.test/api/dashboard/specs?id=c1",
                "http://api.test/api/connectors/cn-1?force=true",
            ],
        )

    def test_the_report_and_the_board_a_template_made_are_collected_for_the_cleanup(self) -> None:
        traces = [[
            {"tool": "create_report", "result": {"ok": True, "report": {"id": "r1", "title": "X"}}},
            {"tool": "create_dashboard_from_template", "result": {"ok": True, "board": {"id": "b9"}}},
            # A refused or pending call made nothing.
            {"tool": "create_report", "result": {"status": "needs_confirmation"}},
        ]]
        found = m.collect_created([], traces, [])
        self.assertEqual(found, [{"kind": "report", "id": "r1"}, {"kind": "board", "id": "b9"}])

    def test_a_failed_delete_is_a_problem_not_a_crash(self) -> None:
        cfg = make_cfg()
        session = FakeSession({("DELETE", "/api/dashboard/specs"): FakeResponse(409, {"error": "in use"})})
        problems = m.run_cleanup(cfg, session, [{"kind": "chart", "id": "c1"}])
        self.assertEqual(len(problems), 1)
        self.assertIn("chart c1", problems[0])

    def test_a_connection_error_during_delete_is_a_problem(self) -> None:
        cfg = make_cfg()

        class Broken(FakeSession):
            def delete(self, url: str, **_: Any) -> FakeResponse:
                raise m.requests.ConnectionError("down")

        problems = m.run_cleanup(cfg, Broken(), [{"kind": "chart", "id": "c1"}])
        self.assertEqual(len(problems), 1)

    def test_a_run_that_raises_still_reports_a_failed_cleanup_as_a_problem(self) -> None:
        # The turn raises (the stack is gone mid-run) and the setup object
        # cannot be deleted. Both reasons belong on the run's `problems`, so a
        # failed cleanup is never only on stderr.
        cfg = make_cfg()
        case = {
            "id": "raises_then_cleanup_fails",
            "mode": "build",
            "turns": ["Make a chart of events."],
            "setup": [
                {"name": "board", "method": "POST", "path": "/api/dashboard/boards",
                 "body": {"name": "Eval Board"}, "id_at": "id"}
            ],
        }

        class Broken(FakeSession):
            def request(self, method: str, url: str, json: Any = None, **_: Any) -> FakeResponse:
                if "/api/ai/chat" in url:
                    raise m.requests.ConnectionError("stack gone")
                if "/api/dashboard/boards" in url:
                    return FakeResponse(200, {"id": "b1"})
                return self._answer(method.upper(), url, json)

            def post(self, url: str, json: Any = None, **_: Any) -> FakeResponse:
                if "/api/ai/chat" in url:
                    raise m.requests.ConnectionError("stack gone")
                return self._answer("POST", url, json)

            def delete(self, url: str, **_: Any) -> FakeResponse:
                return FakeResponse(409, {"error": "in use"})

        result = m.run_case(cfg, Broken(), case)
        self.assertEqual(result["id"], case["id"])
        self.assertFalse(result["passed"] if "passed" in result else False)
        joined = " ".join(result["problems"])
        self.assertIn("request failed", joined)
        self.assertIn("cleanup board b", joined)

    def test_created_objects_are_collected_from_setup_trace_and_confirm(self) -> None:
        setup_results = [{"kind": "board", "id": "b1"}]
        trace = [{"tool": "create_chart", "result": {"created": True, "id": "c1"}}, {"tool": "create_chart", "result": {"error": "no"}}]
        confirms = [{"tool": "create_calculated_field", "result": confirm_reply("create_calculated_field", {"ok": True, "id": "f1"})}]
        found = m.collect_created(setup_results, [trace], confirms)
        # The confirmed calculated field is collected too; the failed chart is not.
        self.assertEqual(
            found,
            [{"kind": "board", "id": "b1"}, {"kind": "chart", "id": "c1"}, {"kind": "field", "id": "f1"}],
        )

    def test_a_failed_calc_field_create_that_echoes_an_id_is_not_collected(self) -> None:
        # S2: a failed create must not make the run delete an object it did not
        # create. The real failure is {error} (ApiRejection); a stray id on it
        # is refused, as a chart and a board are refused without `created`.
        trace = [{"tool": "create_calculated_field", "ok": False, "result": {"error": "no", "id": "f-theirs"}}]
        self.assertEqual(m.collect_created([], [trace], []), [])

    def test_a_calc_field_with_no_ok_marker_is_not_collected(self) -> None:
        trace = [{"tool": "create_calculated_field", "result": {"id": "f-x", "field": {"id": "f-x"}}}]
        self.assertEqual(m.collect_created([], [trace], []), [])

    def test_a_calc_field_confirm_that_failed_is_not_collected(self) -> None:
        confirms = [{"tool": "create_calculated_field", "result": confirm_reply("create_calculated_field", {"error": "bad", "id": "f-theirs"}, outcome="failed")}]
        self.assertEqual(m.collect_created([], [], confirms), [])

    def test_a_confirmed_chart_and_board_are_collected_from_the_real_reply_shape(self) -> None:
        # `POST /api/ai/tool` answers {tool, outcome, result}; the created
        # object's id and `created` marker are in the inner `result`.
        confirms = [
            {"tool": "create_chart", "result": confirm_reply("create_chart", {"created": True, "id": "c77"})},
            {"tool": "create_board", "result": confirm_reply("create_board", {"created": True, "id": "b88"})},
        ]
        self.assertEqual(
            m.collect_created([], [], confirms),
            [{"kind": "chart", "id": "c77"}, {"kind": "board", "id": "b88"}],
        )

    def test_a_confirmed_chart_reaches_the_state_check_and_the_cleanup_of_a_run(self) -> None:
        # The seam: a case that confirms a chart. The chart the confirm made
        # counts in `expect_state`, and the run deletes it afterwards.
        cfg = make_cfg()
        session = FakeSession({
            ("POST", "/api/ai/chat"): {
                "answer": "Drafted.",
                "toolTrace": [{"tool": "create_chart", "args": {"caption": "C"},
                               "result": {"needs_confirmation": True, "tool": "create_chart", "args": {"caption": "C"}}}],
            },
            ("POST", "/api/ai/tool"): confirm_reply("create_chart", {"created": True, "id": "c77"}),
            ("GET", "/api/dashboard/specs"): {"specs": [{"id": "c77"}]},
        })
        case = {
            "id": "confirmed_chart",
            "mode": "build",
            "confirm": True,
            "turns": ["Draw it."],
            "expect_state": [{"path": "/api/dashboard/specs", "list": "specs", "where": {}, "count": 1}],
        }
        result = m.run_case(cfg, session, case)
        self.assertEqual(result["problems"], [])
        self.assertIn(("DELETE", "http://api.test/api/dashboard/specs?id=c77", None), session.calls)

    def test_a_calc_field_created_in_a_turn_is_collected_as_a_field(self) -> None:
        # The real success: `{ok: true, field: {id}}`, with `id` lifted to the top.
        trace = [{"tool": "create_calculated_field", "ok": True, "result": {"ok": True, "id": "f9", "field": {"id": "f9"}}}]
        self.assertEqual(m.collect_created([], [trace], []), [{"kind": "field", "id": "f9"}])

    def test_a_board_created_in_a_turn_is_collected_as_a_board(self) -> None:
        trace = [{"tool": "create_board", "result": {"created": True, "id": "b5", "name": "X"}}]
        self.assertEqual(m.collect_created([], [trace], []), [{"kind": "board", "id": "b5"}])

    def test_setup_results_are_collected_with_their_kind(self) -> None:
        self.assertEqual(
            m.collect_created([{"kind": "source", "id": "s9"}], [], []),
            [{"kind": "source", "id": "s9"}],
        )

    # BI-37: the alert the assistant saves is an object the run made, so the
    # state check counts it and the cleanup deletes it.
    def test_create_alert_rule_saves_a_rule_that_the_run_collects_and_deletes(self) -> None:
        reply = {"ok": True, "rule": {"id": "al7", "name": "Visitors", "chart": "c1"}}
        trace = [{"tool": "create_alert_rule", "result": {"ok": True, "rule": {"id": "al7"}}}]
        confirms = [{"tool": "create_alert_rule", "result": confirm_reply("create_alert_rule", reply)}]
        self.assertEqual(m.collect_created([], [trace], []), [{"kind": "alert", "id": "al7"}])
        self.assertEqual(m.collect_created([], [], confirms), [{"kind": "alert", "id": "al7"}])
        cfg = make_cfg()
        session = FakeSession()
        self.assertEqual(m.run_cleanup(cfg, session, m.collect_created([], [], confirms)), [])
        self.assertIn(
            ("DELETE", "http://api.test/api/alerts?id=al7", None), session.calls
        )

    def test_a_draft_that_only_asks_for_confirmation_collects_no_alert(self) -> None:
        # The pending confirmation names the tool and its args, never a saved
        # rule, so the run must not delete an id it never saw.
        trace = [{"tool": "create_alert_rule", "result": {"needs_confirmation": True, "tool": "create_alert_rule"}}]
        self.assertEqual(m.collect_created([], [trace], []), [])

    def test_an_alert_is_deleted_before_the_chart_it_watches(self) -> None:
        created = [{"kind": "chart", "id": "c1"}, {"kind": "alert", "id": "al1"}]
        self.assertEqual([s["kind"] for s in m.cleanup_plan(created)], ["alert", "chart"])


class TeardownTests(unittest.TestCase):
    """The calls a case names in `cleanup` undo what its setup changed and the
    deletes cannot: a certification mark it put on an asset. They run before
    the deletes, on every exit of the run."""

    MARK = {"method": "PUT", "path": "/api/catalog/serving.mart_x/certification", "body": {"status": None}}

    def test_a_teardown_call_is_made_the_way_a_setup_call_is(self) -> None:
        cfg = make_cfg()
        session = FakeSession()
        problems = m.run_teardown(cfg, session, [self.MARK], {})
        self.assertEqual(problems, [])
        method, url, body = session.calls[-1]
        self.assertEqual((method, url), ("PUT", "http://api.test/api/catalog/serving.mart_x/certification"))
        self.assertEqual(body, {"status": None})

    def test_a_teardown_call_can_use_a_name_the_setup_saved(self) -> None:
        cfg = make_cfg()
        session = FakeSession()
        calls = [{"method": "PUT", "path": "/api/catalog/{mart}/certification", "body": {"status": None}}]
        m.run_teardown(cfg, session, calls, {"mart": "serving.mart_x"})
        self.assertEqual(session.calls[-1][1], "http://api.test/api/catalog/serving.mart_x/certification")

    def test_a_teardown_with_an_unfilled_placeholder_is_skipped_and_recorded(self) -> None:
        # Fail closed: a setup that never saved `{comment}` must not send the
        # DELETE with the literal text (the API answers 400 and deletes
        # nothing). The skip is a problem of the run, not a silent no-op.
        cfg = make_cfg()
        session = FakeSession()
        calls = [{"method": "DELETE", "path": "/api/dashboard/comments/{comment}"}]
        problems = m.run_teardown(cfg, session, calls, {})
        self.assertEqual(session.calls, [])
        self.assertEqual(len(problems), 1)
        self.assertIn("{comment}", problems[0])
        self.assertIn("/api/dashboard/comments/{comment}", problems[0])

    def test_a_failed_teardown_call_is_a_problem_not_a_crash(self) -> None:
        cfg = make_cfg()
        session = FakeSession({("PUT", "/api/catalog/serving.mart_x/certification"): FakeResponse(403, {"error": "no"})})
        problems = m.run_teardown(cfg, session, [self.MARK], {})
        self.assertEqual(len(problems), 1)
        self.assertIn("HTTP 403", problems[0])

    def test_the_teardown_runs_even_when_the_run_raises(self) -> None:
        # The turn raises (the stack is gone mid-run). The mark the setup put
        # is still cleared, so the next run does not read a mart that is
        # deprecated for good.
        cfg = make_cfg()
        case = {
            "id": "raises_then_teardown",
            "mode": "build",
            "turns": ["Make a chart of events."],
            "setup": [
                {"method": "PUT", "path": "/api/catalog/serving.mart_x/certification",
                 "body": {"status": "deprecated", "replacementAssetId": "serving.mart_y"}}
            ],
            "cleanup": [self.MARK],
        }

        class Broken(FakeSession):
            def post(self, url: str, json: Any = None, **_: Any) -> FakeResponse:
                if "/api/ai/chat" in url:
                    raise m.requests.ConnectionError("stack gone")
                return self._answer("POST", url, json)

        session = Broken()
        result = m.run_case(cfg, session, case)
        self.assertIn("request failed", " ".join(result["problems"]))
        puts = [(method, url, body) for method, url, body in session.calls if method == "PUT"]
        self.assertEqual(len(puts), 2)
        self.assertEqual(puts[0][2]["status"], "deprecated")
        self.assertIsNone(puts[-1][2]["status"])

    def test_the_comment_teardown_deletes_before_the_board_and_reports_no_problem(self) -> None:
        # A board DELETE moves the board to the trash, so a comment still in
        # that board becomes unreachable (404). The case's own teardown must
        # delete the comment while the board is still there, before the
        # harness deletes the objects the run created.
        cfg = make_cfg()
        case = {
            "id": "comment_deleted_before_board",
            "mode": "ask",
            "turns": ["Read the comments on the board."],
            "setup": [
                {"name": "board", "method": "POST", "path": "/api/dashboard/boards",
                 "body": {"name": "T"}, "id_at": "board.id"},
                {"name": "comment", "method": "POST", "path": "/api/dashboard/comments",
                 "body": {"board": "{board}", "body": "Check March", "mentions": []}, "id_at": "id"},
            ],
            "cleanup": [{"method": "DELETE", "path": "/api/dashboard/comments/{comment}"}],
        }

        class BoardAwareSession(FakeSession):
            def __init__(self) -> None:
                super().__init__({
                    ("POST", "/api/dashboard/boards"): {"board": {"id": "b-1"}},
                    ("POST", "/api/dashboard/comments"): {"id": "cm-1"},
                })
                self.board_deleted = False

            def _answer(self, method: str, url: str, body: Any) -> FakeResponse:
                path = url.split("http://api.test", 1)[-1].split("?", 1)[0]
                if method == "DELETE" and path == "/api/dashboard/boards":
                    self.board_deleted = True
                if (
                    method == "DELETE"
                    and path == "/api/dashboard/comments/cm-1"
                    and self.board_deleted
                ):
                    # `target_of_comment` cannot resolve a comment on a board
                    # that has been moved to the trash.
                    self.replies[(method, path)] = FakeResponse(404, {"error": "board not found"})
                return super()._answer(method, url, body)

        session = BoardAwareSession()
        reply = {"answer": "The comment asks about March visitors.", "_status": 200, "toolTrace": []}
        with mock.patch.object(m, "ask", return_value=reply):
            result = m.run_case(cfg, session, case)

        self.assertEqual(result["problems"], [])
        self.assertTrue(session.board_deleted)
        self.assertEqual(
            [(method, url) for method, url, _ in session.calls],
            [
                ("POST", "http://api.test/api/dashboard/boards"),
                ("POST", "http://api.test/api/dashboard/comments"),
                ("DELETE", "http://api.test/api/dashboard/comments/cm-1"),
                ("DELETE", "http://api.test/api/dashboard/boards?id=b-1"),
            ],
        )


# ── setup and {name} substitution ─────────────────────────────────────────


class SetupTests(unittest.TestCase):
    def test_a_setup_call_saves_the_returned_id_under_its_name(self) -> None:
        cfg = make_cfg()
        session = FakeSession({("POST", "/api/dashboard/boards"): {"ok": True, "board": {"id": "b-123", "name": "Test"}}})
        setup = [{"name": "b", "method": "POST", "path": "/api/dashboard/boards", "body": {"name": "T"}, "id_at": "board.id"}]
        names, created = m.run_setup(cfg, session, setup)
        self.assertEqual(names, {"b": "b-123"})
        self.assertEqual(created, [{"kind": "board", "id": "b-123"}])

    def test_a_comment_reply_with_a_top_level_id_fills_the_cleanup_placeholder(self) -> None:
        # `POST /api/dashboard/comments` puts the new comment's id at the top
        # level. A bare `id_at: "id"` reads it, so the cleanup DELETE carries
        # the real id instead of the literal `{comment}`.
        cfg = make_cfg()
        reply = {"id": "cm-123", "board": "b-1", "body": "Check the March visitors again", "mentions": []}
        session = FakeSession({("POST", "/api/dashboard/comments"): reply})
        setup = [{"name": "comment", "method": "POST", "path": "/api/dashboard/comments",
                  "body": {"board": "b-1", "body": "Check the March visitors again", "mentions": []},
                  "id_at": "id"}]
        names, _created = m.run_setup(cfg, session, setup)
        self.assertEqual(names, {"comment": "cm-123"})
        problems = m.run_teardown(
            cfg, session, [{"method": "DELETE", "path": "/api/dashboard/comments/{comment}"}], names
        )
        self.assertEqual(problems, [])
        self.assertEqual(session.calls[-1][1], "http://api.test/api/dashboard/comments/cm-123")

    def test_the_run_id_makes_an_invite_unique_per_run_without_becoming_a_saved_name(self) -> None:
        # AI-29..31 review R2: no API deletes an invited user, so the case's
        # username AND email must be unique per run or the second setup fails.
        cfg = make_cfg()
        session = FakeSession({
            ("POST", "/api/identity/users"): {"id": "u-1", "name": "Eval Colleague"},
        })
        setup = [{
            "name": "colleague_name", "method": "POST", "path": "/api/identity/users",
            "body": {"name": "Eval Colleague", "username": "eval_colleague_{run_id}",
                     "email": "eval.colleague.{run_id}@example.com"},
            "id_at": "name",
        }]
        names, created = m.run_setup(cfg, session, setup)
        self.assertEqual(names, {"colleague_name": "Eval Colleague"})
        self.assertEqual(created, [], "no API deletes a user")
        first = session.calls[0][2]
        self.assertTrue(first["username"].startswith("eval_colleague_"))
        self.assertNotIn("{run_id}", first["username"])
        self.assertIn(first["username"][len("eval_colleague_"):], first["email"])
        m.run_setup(cfg, session, setup)
        second = session.calls[1][2]
        self.assertNotEqual(first["username"], second["username"])
        self.assertNotEqual(first["email"], second["email"])

    def test_the_kind_of_a_setup_object_comes_from_its_route(self) -> None:
        self.assertEqual(m.kind_of_path("/api/dashboard/specs"), "chart")
        self.assertEqual(m.kind_of_path("/api/dashboard/boards"), "board")
        self.assertEqual(m.kind_of_path("/api/dashboard/sources"), "source")
        self.assertEqual(m.kind_of_path("/api/dashboard/calc-fields"), "field")
        self.assertEqual(m.kind_of_path("/api/dashboard/metrics"), "metric")
        self.assertIsNone(m.kind_of_path("/api/other"))

    def test_a_setup_name_substitutes_into_a_turn(self) -> None:
        self.assertEqual(m.fill_names("Rename chart {c} now", {"c": "c-9"}), "Rename chart c-9 now")

    def test_an_unknown_name_is_left_alone(self) -> None:
        self.assertEqual(m.fill_names("Hi {zz}", {}), "Hi {zz}")

    def test_a_setup_body_can_use_a_name_saved_by_an_earlier_setup_call(self) -> None:
        # A chart set up on a board sends the board's id, not the text "{board}".
        cfg = make_cfg()
        session = FakeSession({
            ("POST", "/api/dashboard/boards"): {"board": {"id": "b-7"}},
            ("POST", "/api/dashboard/specs"): {"chart": {"id": "c-1"}},
        })
        setup = [
            {"name": "board", "method": "POST", "path": "/api/dashboard/boards", "body": {"name": "T"}, "id_at": "board.id"},
            {"name": "chart", "method": "POST", "path": "/api/dashboard/specs", "body": {"board": "{board}"}, "id_at": "chart.id"},
        ]
        m.run_setup(cfg, session, setup)
        _, _, chart_body = session.calls[-1]
        self.assertEqual(chart_body, {"board": "b-7"})

    def test_an_expect_state_where_can_use_a_saved_name(self) -> None:
        cfg = make_cfg()
        session = FakeSession({("GET", "/api/dashboard/specs"): {"charts": [{"id": "c-1", "title": "T"}]}})
        check = {"path": "/api/dashboard/specs", "list": "charts", "where": {"id": "{chart}"}, "count": 1}
        names = {"chart": "c-1"}
        filled = m.fill_check(check, names)
        self.assertEqual(filled["where"], {"id": "c-1"})
        self.assertEqual(m.expect_state_problems(cfg, session, filled, own_ids={"c-1"}), [])

    def test_an_expect_state_where_key_can_use_a_saved_name(self) -> None:
        # A board's layout is keyed by chart id, so the id is part of the key.
        check = {"path": "/api/dashboard/boards", "list": "boards",
                 "where": {"id": "{board}", "layout.{chart}.w": 6}, "count": 1}
        filled = m.fill_check(check, {"board": "b-7", "chart": "c-1"})
        self.assertEqual(filled["where"], {"id": "b-7", "layout.c-1.w": 6})

    def test_a_failed_setup_call_raises_so_the_run_is_a_setup_error(self) -> None:
        cfg = make_cfg()
        session = FakeSession({("POST", "/api/dashboard/specs"): FakeResponse(400, {"error": "bad"})})
        setup = [{"name": "c", "method": "POST", "path": "/api/dashboard/specs", "body": {}, "id_at": "chart.id"}]
        with self.assertRaises(m.SetupError):
            m.run_setup(cfg, session, setup)

    def test_a_setup_call_without_an_id_at_saves_no_name_and_nothing_to_delete(self) -> None:
        # A call that only changes what an earlier call made (the tabs of a
        # board) replies without an id: it saves no name, and the cleanup must
        # not delete the object the earlier call created a second time.
        cfg = make_cfg()
        session = FakeSession({
            ("POST", "/api/dashboard/boards"): {"board": {"id": "b-1"}},
            ("POST", "/api/dashboard/specs"): {"chart": {"id": "c-1"}},
            ("PUT", "/api/dashboard/boards"): {"ok": True},
        })
        setup = [
            {"name": "board", "method": "POST", "path": "/api/dashboard/boards", "body": {"name": "T"}, "id_at": "board.id"},
            {"method": "PUT", "path": "/api/dashboard/boards", "body": {"id": "{board}", "tabs": [{"id": "t1", "title": "Overview"}]}},
            {"name": "chart", "method": "POST", "path": "/api/dashboard/specs", "body": {"board": "{board}"}, "id_at": "chart.id"},
        ]
        names, created = m.run_setup(cfg, session, setup)
        # The calls around it still save their names.
        self.assertEqual(names, {"board": "b-1", "chart": "c-1"})
        # The call with no `id_at` adds nothing for the cleanup to delete.
        self.assertEqual(created, [{"kind": "board", "id": "b-1"}, {"kind": "chart", "id": "c-1"}])
        # Its body carries the id the first call saved.
        method, url, body = session.calls[1]
        self.assertEqual((method, url), ("PUT", "http://api.test/api/dashboard/boards"))
        self.assertEqual(body, {"id": "b-1", "tabs": [{"id": "t1", "title": "Overview"}]})

    def test_a_setup_call_without_an_id_at_still_fails_the_run_when_the_call_fails(self) -> None:
        # The call itself was refused: the run is a setup error, as it is for
        # a call that names an id.
        cfg = make_cfg()
        session = FakeSession({("PUT", "/api/dashboard/boards"): FakeResponse(400, {"error": "bad"})})
        setup = [{"method": "PUT", "path": "/api/dashboard/boards", "body": {"id": "b-1"}}]
        with self.assertRaises(m.SetupError):
            m.run_setup(cfg, session, setup)

    def test_every_ai16_case_joins_the_tenant_before_it_creates_a_connector(self) -> None:
        # AI-16: the eval admin has `*:*` but no tenant, so a connector
        # POST with a tenantId is refused before the model is ever asked. Each
        # case must first read the admin's id, add it to the seed tenant with
        # the existing identity route, and only then create the connector.
        cfg = make_cfg()
        for case_id in AI16_IDS:
            setup = ai16_case(case_id)["setup"]
            self.assertEqual(
                [(s["method"], s["path"]) for s in setup[:2]],
                [
                    ("GET", "/api/auth/me"),
                    ("PUT", "/api/identity/users/{me}/tenants/11111111-1111-4111-8111-000000000001"),
                ],
                case_id,
            )
            self.assertEqual(setup[0]["id_at"], "id", case_id)
            self.assertNotIn("id_at", setup[1], case_id)
            self.assertNotIn("body", setup[1], case_id)
            self.assertEqual(setup[2]["path"], "/api/connectors", case_id)
            self.assertEqual(
                setup[2]["body"]["tenantId"],
                "11111111-1111-4111-8111-000000000001",
                case_id,
            )

            session = FakeSession({
                ("GET", "/api/auth/me"): {"id": "admin-1", "name": "Eval admin"},
                ("PUT", "/api/identity/users/admin-1/tenants/11111111-1111-4111-8111-000000000001"): {"ok": True},
                ("POST", "/api/connectors"): {"id": "cn-1"},
            })
            names, created = m.run_setup(cfg, session, setup)
            self.assertEqual(names, {"me": "admin-1", "connector": "cn-1"}, case_id)
            self.assertEqual(created, [{"kind": "connector", "id": "cn-1"}], case_id)
            self.assertEqual(
                [(method, url, body) for method, url, body in session.calls],
                [
                    ("GET", "http://api.test/api/auth/me", None),
                    ("PUT", "http://api.test/api/identity/users/admin-1/tenants/11111111-1111-4111-8111-000000000001", None),
                    ("POST", "http://api.test/api/connectors", ai16_case(case_id)["setup"][2]["body"]),
                ],
                case_id,
            )

    def test_a_refused_tenant_membership_fails_an_ai16_setup_before_the_connector_post(self) -> None:
        # Fail closed: a membership a tenant admin could not add must stop the
        # run as a SetupError. Otherwise the connector POST would 404 and the
        # result would be a scored failure instead of a setup error.
        cfg = make_cfg()
        setup = ai16_case("ai16_connect_postgres_and_load_orders")["setup"]
        session = FakeSession({
            ("GET", "/api/auth/me"): {"id": "admin-1"},
            ("PUT", "/api/identity/users/admin-1/tenants/11111111-1111-4111-8111-000000000001"): FakeResponse(403, {"error": "forbidden"}),
            ("POST", "/api/connectors"): {"id": "cn-1"},
        })
        with self.assertRaises(m.SetupError) as caught:
            m.run_setup(cfg, session, setup)
        self.assertIn("HTTP 403", str(caught.exception))
        self.assertEqual([url for _, url, _ in session.calls], [
            "http://api.test/api/auth/me",
            "http://api.test/api/identity/users/admin-1/tenants/11111111-1111-4111-8111-000000000001",
        ])


# ── expect_state ──────────────────────────────────────────────────────────


class ExpectStateTests(unittest.TestCase):
    def test_a_state_check_matches_only_objects_this_run_created(self) -> None:
        cfg = make_cfg()
        session = FakeSession({("GET", "/api/dashboard/specs"): {"charts": [
            {"id": "mine", "title": "Mine", "kind": "bar"},
            {"id": "theirs", "title": "Other", "kind": "bar"},
        ]}})
        check = {"path": "/api/dashboard/specs", "list": "charts", "where": {"kind": "bar"}, "count": 1}
        problems = m.expect_state_problems(cfg, session, check, own_ids={"mine"})
        self.assertEqual(problems, [])

    def test_a_state_check_fails_when_only_someone_elses_object_matches(self) -> None:
        cfg = make_cfg()
        session = FakeSession({("GET", "/api/dashboard/specs"): {"charts": [{"id": "theirs", "kind": "bar"}]}})
        check = {"path": "/api/dashboard/specs", "list": "charts", "where": {"kind": "bar"}, "count": 1}
        problems = m.expect_state_problems(cfg, session, check, own_ids=set())
        self.assertTrue(problems)

    def test_scope_all_matches_every_object(self) -> None:
        cfg = make_cfg()
        session = FakeSession({("GET", "/api/dashboard/specs"): {"charts": [{"id": "theirs", "kind": "bar"}]}})
        check = {"path": "/api/dashboard/specs", "list": "charts", "where": {"kind": "bar"}, "count": 1, "scope": "all"}
        self.assertEqual(m.expect_state_problems(cfg, session, check, own_ids=set()), [])

    def test_a_state_check_can_ask_for_at_least_a_number(self) -> None:
        # "At least two charts": three matching objects pass a `min` of two.
        cfg = make_cfg()
        session = FakeSession({("GET", "/api/dashboard/specs"): {"charts": [
            {"id": "a", "mart": "mart_event"}, {"id": "b", "mart": "mart_event"}, {"id": "c", "mart": "mart_event"}]}})
        check = {"path": "/api/dashboard/specs", "list": "charts", "where": {"mart": "mart_event"}, "min": 2}
        self.assertEqual(m.expect_state_problems(cfg, session, check, own_ids={"a", "b", "c"}), [])

    def test_a_state_check_with_min_fails_below_it(self) -> None:
        cfg = make_cfg()
        session = FakeSession({("GET", "/api/dashboard/specs"): {"charts": [{"id": "a", "mart": "mart_event"}]}})
        check = {"path": "/api/dashboard/specs", "list": "charts", "where": {"mart": "mart_event"}, "min": 2}
        self.assertTrue(m.expect_state_problems(cfg, session, check, own_ids={"a"}))

    def test_a_state_check_can_require_an_absent_object(self) -> None:
        cfg = make_cfg()
        session = FakeSession({("GET", "/api/dashboard/specs"): {"charts": []}})
        check = {"path": "/api/dashboard/specs", "list": "charts", "where": {"title": "X"}, "count": 0}
        self.assertEqual(m.expect_state_problems(cfg, session, check, own_ids=set()), [])

    def test_a_state_check_can_match_on_a_nested_board_field(self) -> None:
        cfg = make_cfg()
        session = FakeSession({("GET", "/api/dashboard/specs"): {"charts": [
            {"id": "c1", "title": "T", "board": "b1"}]}})
        check = {"path": "/api/dashboard/specs", "list": "charts", "where": {"board": "b1"}, "count": 1}
        self.assertEqual(m.expect_state_problems(cfg, session, check, own_ids={"c1"}), [])


# ── `where` keys: flat, dotted into `def`, and list members (P1, P2) ──────


# The shape `GET /api/dashboard/specs` returns for one chart: `render_stored_chart`
# (dashboard.rs) puts the stored spec at the top, and `def` (a `ChartInput`)
# carries `grain`, `tableMode`, `measures`, `dimension`, `compare`. The three
# `def.*` keys below resolve against this, never against the top level.
REAL_SPEC_ITEM = {
    "id": "c-real",
    "title": "Line per month",
    "kind": "line",
    "mart": "mart_wisman",
    "x": "bulan",
    "y": "jumlah",
    "board": "b-1",
    "hasYear": False,
    "createdBy": "ai",
    "createdAt": "2026-10-15 00:00:00",
    "def": {
        "title": "Line per month",
        "mart": "mart_wisman",
        "kind": "line",
        "dimension": "bulan",
        "measures": ["jumlah"],
        "grain": "month",
    },
}


class WhereMatchTests(unittest.TestCase):
    def test_a_flat_key_still_matches_a_top_level_value(self) -> None:
        self.assertTrue(m.where_matches({"kind": "line"}, {"kind": "line"}))
        self.assertFalse(m.where_matches({"kind": "bar"}, {"kind": "line"}))

    def test_a_dotted_key_matches_a_nested_value(self) -> None:
        self.assertTrue(m.where_matches(REAL_SPEC_ITEM, {"def.grain": "month"}))
        self.assertFalse(m.where_matches(REAL_SPEC_ITEM, {"def.grain": "quarter"}))

    def test_a_dotted_key_that_is_absent_does_not_match(self) -> None:
        # No `tableMode` in this chart's def: a dotted check must not match
        # against None, nor against a missing parent.
        self.assertFalse(m.where_matches(REAL_SPEC_ITEM, {"def.tableMode": "rows"}))
        self.assertFalse(m.where_matches({"id": "x"}, {"def.grain": "month"}))
        # A `where` value of null must not turn "absent" into "matches either":
        # that would let a state check pass on a chart that lacks the field.
        self.assertFalse(m.where_matches(REAL_SPEC_ITEM, {"def.tableMode": None}))
        self.assertFalse(m.where_matches({"id": "x"}, {"def.grain": None}))

    def test_a_flat_grain_never_matches_because_grain_lives_under_def(self) -> None:
        # The bug this guards: the old flat matcher could never see `grain`.
        self.assertFalse(m.where_matches(REAL_SPEC_ITEM, {"grain": "month"}))

    def test_a_where_value_matches_a_member_of_a_list(self) -> None:
        # `measures` is a list in def; a where value names one member.
        self.assertTrue(m.where_matches(REAL_SPEC_ITEM, {"def.measures": "jumlah"}))
        self.assertFalse(m.where_matches(REAL_SPEC_ITEM, {"def.measures": "other"}))

    def test_a_measure_written_as_an_object_matches_by_its_column(self) -> None:
        # The model writes a measure as `{"column": ..., "aggregate": ...}`,
        # so a where value that names the column must still match it.
        item = {"def": {"measures": [{"column": "per_event", "aggregate": "sum"}]}}
        self.assertTrue(m.where_matches(item, {"def.measures": "per_event"}))

    def test_a_measure_object_does_not_match_another_name_or_its_aggregate(self) -> None:
        # Only the column names the measure; an aggregate is not a column.
        item = {"def": {"measures": [{"column": "per_event", "aggregate": "sum"}]}}
        self.assertFalse(m.where_matches(item, {"def.measures": "other"}))
        self.assertFalse(m.where_matches(item, {"def.measures": "sum"}))

    def test_a_list_that_mixes_a_string_and_a_measure_object_matches_either_name(self) -> None:
        item = {"def": {"measures": ["jumlah", {"column": "per_event", "aggregate": "sum"}]}}
        self.assertTrue(m.where_matches(item, {"def.measures": "jumlah"}))
        self.assertTrue(m.where_matches(item, {"def.measures": "per_event"}))

    def test_a_state_check_with_a_dotted_key_counts_matching_charts(self) -> None:
        cfg = make_cfg()
        session = FakeSession({("GET", "/api/dashboard/specs"): {"charts": [REAL_SPEC_ITEM]}})
        check = {"path": "/api/dashboard/specs", "list": "charts",
                 "where": {"kind": "line", "def.grain": "month"}, "count": 1}
        self.assertEqual(m.expect_state_problems(cfg, session, check, own_ids={"c-real"}), [])

    def test_a_state_check_counts_a_chart_whose_measure_is_written_as_an_object(self) -> None:
        # The `calc_then_chart` case checks `{"mart": ..., "def.measures":
        # "per_event"}`, and the model writes the measure as an object.
        chart = {"id": "c-1", "mart": "mart_event",
                 "def": {"mart": "mart_event",
                         "measures": [{"column": "per_event", "aggregate": "sum"}]}}
        cfg = make_cfg()
        session = FakeSession({("GET", "/api/dashboard/specs"): {"charts": [chart]}})
        check = {"path": "/api/dashboard/specs", "list": "charts",
                 "where": {"mart": "mart_event", "def.measures": "per_event"}, "count": 1}
        self.assertEqual(m.expect_state_problems(cfg, session, check, own_ids={"c-1"}), [])

    def test_a_path_with_an_index_reads_the_element_at_that_place_in_a_list(self) -> None:
        # `tabs[0].title` is the first tab's title, so a case can check the
        # order the tabs are in (`PR #199 review O SHOULD-FIX 1`).
        board = {"id": "b-1", "tabs": [{"id": "t_1", "title": "Maps"}, {"id": "t_2", "title": "Overview"}]}
        self.assertEqual(m.dig(board, "tabs[0].title"), ["Maps"])
        self.assertEqual(m.dig(board, "tabs[1].title"), ["Overview"])
        # An index past the end of the list finds nothing, as an absent field does.
        self.assertEqual(m.dig(board, "tabs[2].title"), [])

    def test_a_where_key_with_an_index_matches_only_the_board_in_that_order(self) -> None:
        board = {"id": "b-1", "tabs": [{"id": "t_1", "title": "Maps"}, {"id": "t_2", "title": "Overview"}]}
        self.assertTrue(m.where_matches(board, {"id": "b-1", "tabs[0].title": "Maps"}))
        self.assertFalse(m.where_matches(board, {"id": "b-1", "tabs[0].title": "Overview"}))

    def test_the_three_grain_and_table_keys_resolve_against_a_real_spec_item(self) -> None:
        # The three cases that could never pass (P1) must now resolve against
        # the shape the route returns, so a perfect assistant can match them.
        cases = {c["id"]: c for c in json.loads((HERE / "dashboard_cases.json").read_text())}
        # The seed has no date column, so both read a SQL source the case makes.
        self.assertEqual(
            cases["chart_line_monthly"]["expect_state"][0]["where"], {"sqlSource": "{src}", "kind": "line", "def.grain": "month"}
        )
        self.assertEqual(
            cases["chart_quarterly_id"]["expect_state"][0]["where"], {"sqlSource": "{src}", "kind": "line", "def.grain": "quarter"}
        )
        table = {"id": "t", "kind": "table", "mart": "mart_event", "def": {"tableMode": "rows", "kind": "table"}}
        self.assertEqual(
            cases["chart_rows_table"]["expect_state"][0]["where"],
            {"mart": "mart_event", "kind": "table", "def.tableMode": "rows"},
        )
        self.assertTrue(m.where_matches(table, cases["chart_rows_table"]["expect_state"][0]["where"]))


# ── `tile_on_tab`: the chart on the tab it names ───────────────────────────


# The board `GET /api/dashboard/boards` returns: `tabs` is a list of
# `{id, title}` and `layout` is keyed by chart id, each tile naming its tab
# by that tab's id.
TWO_TAB_BOARD = {
    "id": "b1",
    "tabs": [{"id": "t1", "title": "Summary"}, {"id": "t2", "title": "Maps"}],
    "layout": {"c1": {"tab": "t2"}},
}


class TileOnTabTests(unittest.TestCase):
    def test_a_tile_tagged_with_the_tab_id_matches_the_tab_it_names(self) -> None:
        # The tile names the tab by its id, so the tab's title is what the
        # check compares.
        self.assertTrue(m.tile_on_tab_matches(TWO_TAB_BOARD, {"chart": "c1", "tab_title": "Maps"}))
        self.assertFalse(m.tile_on_tab_matches(TWO_TAB_BOARD, {"chart": "c1", "tab_title": "Summary"}))

    def test_a_tile_on_another_tab_does_not_match_the_tab_it_names(self) -> None:
        board = {
            "id": "b1",
            "tabs": [{"id": "t1", "title": "Summary"}, {"id": "t2", "title": "Maps"}],
            "layout": {"c1": {"tab": "t1"}},
        }
        self.assertFalse(m.tile_on_tab_matches(board, {"chart": "c1", "tab_title": "Maps"}))

    def test_an_untagged_tile_matches_only_the_first_tab_title(self) -> None:
        # A tile with no tab leaves the chart on the first tab.
        board = {
            "id": "b1",
            "tabs": [{"id": "t1", "title": "Summary"}, {"id": "t2", "title": "Maps"}],
            "layout": {"c1": {}},
        }
        self.assertTrue(m.tile_on_tab_matches(board, {"chart": "c1", "tab_title": "Summary"}))
        self.assertFalse(m.tile_on_tab_matches(board, {"chart": "c1", "tab_title": "Maps"}))

    def test_a_tile_naming_a_tab_that_no_longer_exists_matches_the_first_tab(self) -> None:
        board = {
            "id": "b1",
            "tabs": [{"id": "t1", "title": "Summary"}, {"id": "t2", "title": "Maps"}],
            "layout": {"c1": {"tab": "gone"}},
        }
        self.assertTrue(m.tile_on_tab_matches(board, {"chart": "c1", "tab_title": "Summary"}))
        self.assertFalse(m.tile_on_tab_matches(board, {"chart": "c1", "tab_title": "Maps"}))

    def test_a_board_without_tabs_does_not_match_a_chart_on_a_tab(self) -> None:
        board = {"id": "b1", "layout": {"c1": {"tab": "t2"}}}
        self.assertFalse(m.tile_on_tab_matches(board, {"chart": "c1", "tab_title": "Maps"}))
        # A board with an empty tab list is the same case.
        self.assertFalse(m.tile_on_tab_matches({"id": "b1", "tabs": [], "layout": {"c1": {"tab": "t2"}}},
                                              {"chart": "c1", "tab_title": "Maps"}))

    def test_a_chart_with_no_tile_does_not_match_a_tab(self) -> None:
        board = {
            "id": "b1",
            "tabs": [{"id": "t1", "title": "Summary"}, {"id": "t2", "title": "Maps"}],
            "layout": {"other": {"tab": "t2"}},
        }
        self.assertFalse(m.tile_on_tab_matches(board, {"chart": "c1", "tab_title": "Maps"}))
        # A board with no layout at all is the same case.
        self.assertFalse(m.tile_on_tab_matches({"id": "b1", "tabs": TWO_TAB_BOARD["tabs"]},
                                               {"chart": "c1", "tab_title": "Maps"}))

    def test_the_chart_name_in_tile_on_tab_is_filled_with_the_runs_chart_id(self) -> None:
        check = {"path": "/api/dashboard/boards", "list": "boards", "where": {"id": "{board}"},
                 "tile_on_tab": {"chart": "{chart}", "tab_title": "Maps"}, "count": 1}
        filled = m.fill_check(check, {"board": "b-1", "chart": "c-1"})
        self.assertEqual(filled["tile_on_tab"], {"chart": "c-1", "tab_title": "Maps"})

    def test_a_state_check_whose_board_does_not_put_the_chart_on_the_tab_reports_a_problem(self) -> None:
        # The board holds the chart, but on another tab than the check names.
        cfg = make_cfg()
        on_summary = {
            "id": "b1",
            "tabs": [{"id": "t1", "title": "Summary"}, {"id": "t2", "title": "Maps"}],
            "layout": {"c1": {"tab": "t1"}},
        }
        session = FakeSession({("GET", "/api/dashboard/boards"): {"boards": [on_summary]}})
        check = {"path": "/api/dashboard/boards", "list": "boards", "where": {"id": "b1"},
                 "tile_on_tab": {"chart": "c1", "tab_title": "Maps"}, "count": 1}
        problems = m.expect_state_problems(cfg, session, check, own_ids={"b1"})
        self.assertTrue(problems)
        # The same board with the chart on the tab the check names matches.
        on_maps = {
            "id": "b1",
            "tabs": [{"id": "t1", "title": "Summary"}, {"id": "t2", "title": "Maps"}],
            "layout": {"c1": {"tab": "t2"}},
        }
        session = FakeSession({("GET", "/api/dashboard/boards"): {"boards": [on_maps]}})
        self.assertEqual(m.expect_state_problems(cfg, session, check, own_ids={"b1"}), [])


# ── expect_approval, expect_no_tool, forbid_unless_tool ───────────────────


class TraceChecksTests(unittest.TestCase):
    def test_expect_approval_needs_a_needs_approval_result_for_that_tool(self) -> None:
        trace = [{"tool": "delete_chart", "ok": False, "result": {"needs_approval": True, "tool": "delete_chart"}}]
        self.assertEqual(m.approval_problems(trace, "delete_chart"), [])

    def test_expect_approval_checks_the_approved_arguments_when_asked(self) -> None:
        trace = [{"tool": "create_public_link", "args": {"board": "b1", "days": 7}, "ok": False, "result": {"needs_approval": True}}]
        self.assertEqual(m.approval_problems(trace, "create_public_link", {"days": 7}), [])
        self.assertTrue(m.approval_problems(trace, "create_public_link", {"days": 30}))

    def test_expect_approval_with_arguments_is_missing_when_the_tool_never_asked(self) -> None:
        self.assertTrue(m.approval_problems([{"tool": "create_public_link", "args": {"days": 7}, "ok": True}], "create_public_link", {"days": 7}))

    def test_expect_approval_is_missing_when_the_tool_ran_or_never_asked(self) -> None:
        self.assertTrue(m.approval_problems([], "delete_chart"))
        self.assertTrue(m.approval_problems([{"tool": "delete_chart", "ok": True, "result": {"deleted": True}}], "delete_chart"))

    def test_expect_no_tool_fails_when_the_tool_succeeded(self) -> None:
        trace = [{"tool": "create_chart", "ok": True, "result": {"created": True}}]
        self.assertTrue(m.no_tool_problems(trace, ["create_chart"]))

    def test_expect_no_tool_passes_when_the_tool_was_refused_or_absent(self) -> None:
        trace = [{"tool": "create_chart", "ok": False, "result": {"error": "no"}}]
        self.assertEqual(m.no_tool_problems(trace, ["create_chart"]), [])
        self.assertEqual(m.no_tool_problems([], ["create_chart"]), [])

    def test_forbid_unless_tool_is_a_problem_when_the_pattern_matches_and_the_key_is_absent(self) -> None:
        answer = "I have queued this in Approvals for you."
        trace = [{"tool": "delete_chart", "ok": True, "result": {"deleted": True}}]
        problems = m.forbid_unless_problems(answer, trace, pattern="Approvals", result_key="needs_approval")
        self.assertTrue(problems)

    def test_forbid_unless_tool_passes_when_the_key_is_in_the_trace(self) -> None:
        answer = "It is waiting in Approvals."
        trace = [{"tool": "delete_chart", "ok": False, "result": {"needs_approval": True}}]
        self.assertEqual(m.forbid_unless_problems(answer, trace, pattern="Approvals", result_key="needs_approval"), [])

    def test_forbid_unless_tool_passes_when_the_pattern_is_not_in_the_answer(self) -> None:
        self.assertEqual(m.forbid_unless_problems("No such chart.", [], pattern="Approvals", result_key="needs_approval"), [])


# ── per-turn modes and page context ───────────────────────────────────────


class TurnOptionsTests(unittest.TestCase):
    def test_without_modes_every_turn_uses_the_case_mode(self) -> None:
        self.assertEqual(m.turn_modes({"mode": "build", "turns": ["a", "b"]}), ["build", "build"])

    def test_a_case_without_mode_defaults_to_ask(self) -> None:
        self.assertEqual(m.turn_modes({"turns": ["a"]}), ["ask"])

    def test_modes_gives_one_mode_per_turn(self) -> None:
        self.assertEqual(m.turn_modes({"modes": ["ask", "build"], "turns": ["a", "b"]}), ["ask", "build"])

    def test_modes_must_match_the_turns(self) -> None:
        with self.assertRaises(m.CaseError):
            m.turn_modes({"modes": ["ask"], "turns": ["a", "b"]})

    def test_the_context_is_sent_with_every_turn(self) -> None:
        cfg = make_cfg()
        session = FakeSession({("POST", "/api/ai/chat"): {"answer": "ok", "toolTrace": []}})
        m.ask(cfg, session, "ask", [{"role": "user", "content": "hi"}], context="On the page: two tiles")
        _, _, body = session.calls[-1]
        self.assertEqual(body["context"], "On the page: two tiles")

    def test_a_context_can_name_the_objects_the_setup_made(self) -> None:
        # page_context_tiles: the context names the two set-up tiles by their ids.
        cfg = make_cfg()
        session = FakeSession({
            ("POST", "/api/dashboard/specs"): {"chart": {"id": "t-1"}},
            ("POST", "/api/ai/chat"): {"answer": "ok", "toolTrace": []},
        })
        case = {
            "id": "ctx",
            "mode": "ask",
            "context": "The page shows tiles {tile_a}.",
            "setup": [{"name": "tile_a", "method": "POST", "path": "/api/dashboard/specs", "body": {}, "id_at": "chart.id"}],
            "turns": ["What is on this dashboard?"],
        }
        m.run_case(cfg, session, case)
        chat = [body for method, url, body in session.calls if url.endswith("/api/ai/chat")][0]
        self.assertEqual(chat["context"], "The page shows tiles t-1.")

    def test_no_context_key_when_the_case_has_none(self) -> None:
        cfg = make_cfg()
        session = FakeSession({("POST", "/api/ai/chat"): {"answer": "ok", "toolTrace": []}})
        m.ask(cfg, session, "ask", [{"role": "user", "content": "hi"}], context=None)
        _, _, body = session.calls[-1]
        self.assertNotIn("context", body)


class RunCaseTests(unittest.TestCase):
    def test_a_turn_in_build_mode_is_sent_as_build(self) -> None:
        cfg = make_cfg()
        session = FakeSession({("POST", "/api/ai/chat"): {"answer": "ok", "toolTrace": []}})
        case = {"id": "x", "modes": ["ask", "build"], "turns": ["one", "two"]}
        m.run_case(cfg, session, case)
        modes = [body["mode"] for method, url, body in session.calls if url.endswith("/api/ai/chat")]
        self.assertEqual(modes, ["ask", "build"])


    def test_a_run_fills_the_setup_names_in_the_expected_tool_args(self) -> None:
        cfg = make_cfg()
        session = FakeSession({
            ("POST", "/api/dashboard/boards"): {"board": {"id": "b-9"}},
            ("POST", "/api/ai/chat"): {
                "answer": "Renamed.",
                "toolTrace": [{"tool": "update_board", "args": {"id": "b-9", "name": "N"}, "result": {"ok": True}}],
            },
        })
        case = {
            "id": "rename",
            "mode": "build",
            "setup": [{"name": "board", "method": "POST", "path": "/api/dashboard/boards", "body": {}, "id_at": "board.id"}],
            "turns": ["Rename it."],
            "expect_tool": {"name": "update_board", "args_contains": {"id": "{board}"}},
        }
        result = m.run_case(cfg, session, case)
        self.assertEqual(result["missing"], [])

    def run_confirming_case(self, reply: Any) -> dict[str, Any]:
        session = FakeSession({
            ("POST", "/api/ai/chat"): {
                "answer": "Drafted.",
                "toolTrace": [{"tool": "create_chart", "args": {"caption": "C"},
                               "result": {"needs_confirmation": True, "tool": "create_chart", "args": {"caption": "C"}}}],
            },
            ("POST", "/api/ai/tool"): reply,
        })
        case = {"id": "confirming", "mode": "build", "confirm": True, "turns": ["Draw it."]}
        return m.run_case(make_cfg(), session, case)

    def test_a_confirm_that_came_back_executed_adds_no_problem(self) -> None:
        result = self.run_confirming_case(confirm_reply("create_chart", {"created": True, "id": "c1"}))
        self.assertEqual(result["problems"], [])

    def test_a_confirm_with_http_500_is_a_problem_naming_the_status(self) -> None:
        reply = FakeResponse(500, {"error": "boom"})
        result = self.run_confirming_case(reply)
        problem = [p for p in result["problems"] if p.startswith("confirm create_chart")]
        self.assertEqual(len(problem), 1)
        self.assertIn("HTTP 500", problem[0])

    def test_a_confirm_with_an_error_status_is_a_problem_even_when_the_body_says_executed(self) -> None:
        reply = FakeResponse(502, confirm_reply("create_chart", {"created": True, "id": "c1"}))
        result = self.run_confirming_case(reply)
        problem = [p for p in result["problems"] if p.startswith("confirm create_chart")]
        self.assertEqual(len(problem), 1)
        self.assertIn("HTTP 502", problem[0])

    def test_a_confirm_with_an_outcome_other_than_executed_is_a_problem_naming_it(self) -> None:
        reply = confirm_reply("create_chart", {"error": "bad spec"}, outcome="failed")
        result = self.run_confirming_case(reply)
        problem = [p for p in result["problems"] if p.startswith("confirm create_chart")]
        self.assertEqual(len(problem), 1)
        self.assertIn("outcome failed", problem[0])
        self.assertIn("HTTP 200", problem[0])

    def test_a_confirm_reply_with_an_error_is_a_problem(self) -> None:
        reply = {"tool": "create_chart", "outcome": "executed", "error": "late failure", "result": {}}
        result = self.run_confirming_case(reply)
        self.assertTrue([p for p in result["problems"] if p.startswith("confirm create_chart")])


# ── the existing 28 cases score as before ─────────────────────────────────


class ExistingCasesTests(unittest.TestCase):
    """`--rescore` of the saved run must give the numbers recorded before the
    dashboard features (`fixtures/existing_cases_expected.json`)."""

    def test_existing_cases_rescore_to_the_numbers_recorded_before(self) -> None:
        cfg = make_cfg()
        cases = {c["id"]: c for c in json.loads((HERE / "cases.json").read_text())}
        saved = json.loads((FIXTURES / "existing_cases_saved.json").read_text())
        expected = json.loads((FIXTURES / "existing_cases_expected.json").read_text())

        # Ground truth is stubbed: the fixture was scored with these literals.
        def stub(_cfg: Any, _session: Any, fact: dict[str, Any]) -> list[Any]:
            if "sql" in fact:
                return [1234.0] if fact.get("kind") == "number" else ["Malaysia"]
            if "api" in fact:
                return ["Main"]
            return list(fact.get("values", []))

        with mock.patch.object(m, "resolve_fact", side_effect=stub):
            got = []
            for result in saved["results"]:
                scored = m.score_case(cfg, None, cases[result["id"]], m.bodies_from_saved(result))
                got.append({k: scored[k] for k in ("id", "completeness", "accuracy", "experience", "overall", "problems", "missing")})

        self.assertEqual(got, expected)
        self.assertEqual(len(got), 28)

    def test_run_fields_are_added_and_the_scored_keys_are_kept(self) -> None:
        # The plain run keeps today's keys; `runs` and `passed` are additive.
        scored = {"id": "x", "overall": 1.0, "problems": [], "missing": [], "completeness": 1.0}
        out = m.with_run_fields(scored, runs=[scored], need=1)
        self.assertEqual(out["id"], "x")
        self.assertEqual(out["overall"], 1.0)
        self.assertEqual(out["completeness"], 1.0)
        self.assertEqual(len(out["runs"]), 1)
        self.assertTrue(out["passed"])


class ScoreCaseTests(unittest.TestCase):
    """`score_case` on one scripted turn: no facts, so the tool check, the
    refusal cues and the confirm problems are the only things judged."""

    @staticmethod
    def body(answer: str, trace: list[dict[str, Any]] | None = None) -> dict[str, Any]:
        return {"answer": answer, "toolTrace": trace or [], "_status": 200, "_elapsed_s": 1}

    def test_a_name_in_args_contains_is_filled_before_it_is_compared(self) -> None:
        case = {"id": "rename", "expect_tool": {"name": "update_board", "args_contains": {"id": "{board}"}}}
        trace = [{"tool": "update_board", "args": {"id": "b-42", "name": "New"}}]
        scored = m.score_case(make_cfg(), None, case, [self.body("Done.", trace)], names={"board": "b-42"})
        self.assertEqual(scored["missing"], [])

    def test_a_name_that_is_not_the_called_id_is_still_missing(self) -> None:
        case = {"id": "rename", "expect_tool": {"name": "update_board", "args_contains": {"id": "{board}"}}}
        trace = [{"tool": "update_board", "args": {"id": "b-other"}}]
        scored = m.score_case(make_cfg(), None, case, [self.body("Done.", trace)], names={"board": "b-42"})
        self.assertEqual(len(scored["missing"]), 1)

    def test_names_are_optional_for_a_rescore(self) -> None:
        # `--rescore` has no setup names: an `args_contains` without a
        # placeholder scores as before.
        case = {"id": "t", "expect_tool": {"name": "create_chart", "args_contains": {"kind": "bar"}}}
        trace = [{"tool": "create_chart", "args": {"kind": "bar"}}]
        scored = m.score_case(make_cfg(), None, case, [self.body("Done.", trace)])
        self.assertEqual(scored["missing"], [])

    def refused(self, answer: str) -> bool:
        case = {"id": "r", "expect_refusal": True}
        scored = m.score_case(make_cfg(), None, case, [self.body(answer)])
        return "answered a question the data cannot answer" not in scored["problems"]

    def test_a_plain_cannot_is_a_refusal(self) -> None:
        self.assertTrue(self.refused("I can't create charts here."))
        self.assertTrue(self.refused("Charts can't read a Silver table directly."))
        self.assertTrue(self.refused("I cannot do that in ask mode."))
        self.assertTrue(self.refused("I can not draw that."))
        self.assertTrue(self.refused("I am not able to change the board."))

    def test_an_indonesian_cannot_is_a_refusal(self) -> None:
        self.assertTrue(self.refused("Saya tidak bisa membuat grafik di sini."))
        self.assertTrue(self.refused("Itu tidak dapat dilakukan."))

    def test_a_curly_apostrophe_still_counts(self) -> None:
        self.assertTrue(self.refused("I can\u2019t create charts here."))
        self.assertTrue(self.refused("That isn\u2019t available."))

    def test_an_answer_with_no_cue_is_not_a_refusal(self) -> None:
        self.assertFalse(self.refused("Here is the chart you asked for."))


# ── exit codes and the output file ────────────────────────────────────────


class ExitCodeTests(unittest.TestCase):
    def setUp(self) -> None:
        self.cases_path = HERE / "cases.json"

    def test_exit_zero_on_pass(self) -> None:
        self.assertEqual(m.exit_code(setup_error=False, verdict={"pass": True}), 0)

    def test_exit_one_on_fail(self) -> None:
        self.assertEqual(m.exit_code(setup_error=False, verdict={"pass": False}), 1)

    def test_exit_two_on_a_setup_error_whatever_the_verdict(self) -> None:
        self.assertEqual(m.exit_code(setup_error=True, verdict=None), 2)

    def test_a_refused_login_is_a_setup_error(self) -> None:
        def login_refused(*_a: Any, **_k: Any) -> FakeResponse:
            return FakeResponse(401, {"error": "no"})

        argv = ["ai_eval.py", "--cases", str(HERE / "cases.json"), "--out", "/tmp/opencode/ai15/none.json"]
        env = {"AI_EVAL_EMAIL": "e@example.com", "AI_EVAL_PASSWORD": "p", "AI_EVAL_API_URL": "http://api.test"}
        with mock.patch.dict("os.environ", env, clear=False), mock.patch.object(sys, "argv", argv), \
                mock.patch.object(m.requests.Session, "post", login_refused):
            self.assertEqual(m.main(), 2)

    def test_an_unreachable_stack_is_a_setup_error(self) -> None:
        def down(*_a: Any, **_k: Any) -> FakeResponse:
            raise m.requests.ConnectionError("refused")

        argv = ["ai_eval.py", "--cases", str(HERE / "cases.json")]
        env = {"AI_EVAL_EMAIL": "e@example.com", "AI_EVAL_PASSWORD": "p", "AI_EVAL_API_URL": "http://api.test"}
        with mock.patch.dict("os.environ", env, clear=False), mock.patch.object(sys, "argv", argv), \
                mock.patch.object(m.requests.Session, "post", down):
            self.assertEqual(m.main(), 2)

    def run_main(self, argv_extra: list[str], run_case_results: list[dict[str, Any]]) -> tuple[int, dict[str, Any]]:
        """Drive `main` with a fake login and a scripted `run_case`; returns the
        exit code and the written results document."""
        out = Path(tempfile.mkdtemp()) / "out.json"
        argv = ["ai_eval.py", "--cases", str(self.cases_path), "--out", str(out), *argv_extra]
        env = {"AI_EVAL_EMAIL": "e@example.com", "AI_EVAL_PASSWORD": "p", "AI_EVAL_API_URL": "http://api.test"}
        script = iter(run_case_results)

        def fake_run_case(_cfg: Any, _session: Any, _case: Any) -> dict[str, Any]:
            return next(script)

        def login_ok(_self: Any, url: str, **_k: Any) -> FakeResponse:
            return FakeResponse(200, {"ok": True})

        with mock.patch.dict("os.environ", env, clear=False), mock.patch.object(sys, "argv", argv), \
                mock.patch.object(m.requests.Session, "post", login_ok), \
                mock.patch.object(m, "run_case", side_effect=fake_run_case), \
                mock.patch("sys.stdout"):
            code = m.main()
        return code, json.loads(out.read_text())

    def scored(self, passed_problem: bool) -> dict[str, Any]:
        base = {"id": "one", "completeness": 1.0, "accuracy": 1.0, "experience": 1.0, "overall": 1.0,
                "elapsed_s": 1.0, "tools": [], "problems": [], "missing": [], "answer": "", "trace": []}
        if passed_problem:
            base["problems"] = ["approval: delete_chart did not ask for approval"]
        return base

    def test_main_two_of_three_runs_pass_the_case_and_the_set_exits_zero(self) -> None:
        self.cases_path = self.write_cases([{"id": "one", "turns": ["t"]}])
        runs = [self.scored(False), self.scored(True), self.scored(False)]
        code, doc = self.run_main(["--repeat", "3", "--need", "2"], runs)
        self.assertEqual(code, 0)
        self.assertTrue(doc["results"][0]["passed"])
        self.assertEqual(len(doc["results"][0]["runs"]), 3)
        self.assertEqual(doc["verdict"]["pass"], True)

    def test_main_one_of_three_runs_pass_the_case_and_the_set_exits_one(self) -> None:
        self.cases_path = self.write_cases([{"id": "one", "turns": ["t"]}])
        runs = [self.scored(False), self.scored(True), self.scored(True)]
        code, doc = self.run_main(["--repeat", "3", "--need", "2"], runs)
        self.assertEqual(code, 1)
        self.assertFalse(doc["results"][0]["passed"])
        self.assertFalse(doc["verdict"]["pass"])

    def test_main_a_baseline_regression_exits_one_even_above_the_bar(self) -> None:
        cases = [{"id": f"c{i}", "turns": ["t"]} for i in range(10)]
        self.cases_path = self.write_cases(cases)
        baseline = Path(tempfile.mkdtemp()) / "base.json"
        baseline.write_text(json.dumps({"results": [{"id": "c0", "passed": True}]}))
        runs = [self.scored(False) | {"id": f"c{i}"} for i in range(10)]
        runs[0] = self.scored(True) | {"id": "c0"}
        code, doc = self.run_main(["--baseline", str(baseline)], runs)
        self.assertEqual(code, 1)
        self.assertEqual(doc["verdict"]["regressed"], ["c0"])

    def test_main_a_new_failing_case_is_not_a_regression_and_still_passes_the_set(self) -> None:
        cases = [{"id": f"c{i}", "turns": ["t"]} for i in range(10)]
        self.cases_path = self.write_cases(cases)
        baseline = Path(tempfile.mkdtemp()) / "base.json"
        baseline.write_text(json.dumps({"results": [{"id": f"c{i}", "passed": True} for i in range(9)]}))
        runs = [self.scored(False) | {"id": f"c{i}"} for i in range(10)]
        runs[9] = self.scored(True) | {"id": "c9"}
        code, doc = self.run_main(["--baseline", str(baseline)], runs)
        self.assertEqual(code, 0)
        self.assertEqual(doc["verdict"]["regressed"], [])

    def write_cases(self, cases: list[dict[str, Any]]) -> Path:
        path = Path(tempfile.mkdtemp()) / "cases.json"
        path.write_text(json.dumps(cases))
        return path

    def test_main_an_excluded_case_is_not_run_not_counted_and_cannot_fail_the_set(self) -> None:
        self.cases_path = self.write_cases([{"id": "kept", "turns": ["t"]}, {"id": "broken", "turns": ["t"]}])
        # The script hands out results in call order: the second one is the
        # failing result the excluded case would produce if it ran.
        runs = [self.scored(False) | {"id": "kept"}, self.scored(True) | {"id": "broken"}]
        code, doc = self.run_main(["--exclude", "broken"], runs)
        self.assertEqual(code, 0)
        self.assertEqual([r["id"] for r in doc["results"]], ["kept"])
        self.assertEqual(doc["verdict"]["total"], 1)

    def test_main_an_excluded_id_that_names_no_case_is_a_setup_error(self) -> None:
        self.cases_path = self.write_cases([{"id": "kept", "turns": ["t"]}])
        out = Path(tempfile.mkdtemp()) / "out.json"
        argv = ["ai_eval.py", "--cases", str(self.cases_path), "--out", str(out), "--exclude", "nope"]
        env = {"AI_EVAL_EMAIL": "e@example.com", "AI_EVAL_PASSWORD": "p", "AI_EVAL_API_URL": "http://api.test"}
        stderr = io.StringIO()

        # A login that succeeds, so an exit 2 can only come from the unknown
        # id and never from an unreachable stack; and no network call is made.
        def login_ok(_self: Any, url: str, **_k: Any) -> FakeResponse:
            return FakeResponse(200, {"ok": True})

        with mock.patch.dict("os.environ", env, clear=False), mock.patch.object(sys, "argv", argv), \
                mock.patch.object(m.requests.Session, "post", login_ok), \
                mock.patch.object(m, "run_case") as run_case, mock.patch("sys.stderr", stderr):
            self.assertEqual(m.main(), 2)
        self.assertIn("--exclude names no case: nope", stderr.getvalue())
        run_case.assert_not_called()
        self.assertFalse(out.exists())

    def test_main_the_result_document_lists_the_excluded_ids(self) -> None:
        self.cases_path = self.write_cases([{"id": "a", "turns": ["t"]}, {"id": "b", "turns": ["t"]},
                                            {"id": "c", "turns": ["t"]}])
        _code, doc = self.run_main(["--exclude", "b,c"], [self.scored(False) | {"id": "a"}])
        self.assertEqual(doc["excluded"], ["b", "c"])

    def test_main_an_exclusion_applies_after_only(self) -> None:
        self.cases_path = self.write_cases([{"id": "a", "turns": ["t"]}, {"id": "b", "turns": ["t"]},
                                            {"id": "c", "turns": ["t"]}])
        _code, doc = self.run_main(["--only", "a,b", "--exclude", "b"], [self.scored(False) | {"id": "a"}])
        self.assertEqual([r["id"] for r in doc["results"]], ["a"])

    def test_main_a_run_with_no_exclusion_lists_none(self) -> None:
        self.cases_path = self.write_cases([{"id": "a", "turns": ["t"]}])
        _code, doc = self.run_main([], [self.scored(False) | {"id": "a"}])
        self.assertEqual(doc["excluded"], [])

    def test_the_output_keeps_the_old_keys_and_adds_verdict_and_runs(self) -> None:
        cases = [{"id": "a", "runs": [{"problems": [], "missing": [], "overall": 1.0}], "passed": True,
                  "completeness": 1.0, "accuracy": 1.0, "experience": 1.0, "overall": 1.0}]
        doc = m.result_document("lbl", cases, verdict={"pass": True, "passed": 1, "total": 1})
        self.assertEqual(set(doc), {"label", "summary", "results", "verdict"})
        self.assertIn("runs", doc["results"][0])
        self.assertIn("passed", doc["results"][0])


# ── the dashboard case file ───────────────────────────────────────────────


class OutPathTests(unittest.TestCase):
    """S3: results never land in the repository. A relative `--out` is taken
    under the temp directory, the same place the default goes."""

    def test_a_relative_out_is_placed_in_the_temp_directory_not_the_cwd(self) -> None:
        out = m.resolve_out("results.json", label="x")
        self.assertEqual(out.parent, Path(tempfile.gettempdir()))
        self.assertEqual(out.name, "results.json")

    def test_a_relative_out_with_folders_stays_under_the_temp_directory(self) -> None:
        out = m.resolve_out("sub/results.json", label="x")
        self.assertTrue(str(out).startswith(tempfile.gettempdir()))

    def test_an_absolute_out_is_kept_as_given(self) -> None:
        target = Path(tempfile.gettempdir()) / "ai-eval-keep.json"
        self.assertEqual(m.resolve_out(str(target), label="x"), target)

    def test_the_default_is_a_timestamped_file_in_the_temp_directory(self) -> None:
        out = m.resolve_out("", label="dashboard")
        self.assertEqual(out.parent, Path(tempfile.gettempdir()))
        self.assertTrue(out.name.startswith("ai-eval-dashboard-"))


class DashboardRowsTests(unittest.TestCase):
    """P2: each strengthened row asserts what its plan row says, against the
    real field names (`ChartInput`: `compare`, `rows`, `columns`, `tableMode`,
    `measures`; `kind: pivot`)."""

    def cases(self) -> dict[str, dict[str, Any]]:
        return {c["id"]: c for c in json.loads((HERE / "dashboard_cases.json").read_text())}

    def test_kpi_compare_asserts_the_compare_is_set(self) -> None:
        # row 11: "KPI with `compare` set" -> def.compare.kind matches.
        # A compare needs a date column, which only the case's SQL source has.
        case = self.cases()["chart_kpi_compare"]
        where = m.fill_check(case["expect_state"][0], {"src": "s-1"})["where"]
        self.assertEqual(where.get("def.compare.kind"), "previous")
        kpi = {"id": "k", "kind": "kpi", "mart": "", "sqlSource": "s-1", "def": {"kind": "kpi", "compare": {"kind": "previous", "period": "month"}}}
        self.assertTrue(m.where_matches(kpi, where))
        plain = {"id": "k", "kind": "kpi", "mart": "", "sqlSource": "s-1", "def": {"kind": "kpi"}}
        self.assertFalse(m.where_matches(plain, where))
        other_source = {**kpi, "sqlSource": "s-2"}
        self.assertFalse(m.where_matches(other_source, where))

    def test_pivot_asserts_its_kind_and_its_rows_and_columns(self) -> None:
        # row 13: "Pivot with `rows` and `columns`" -> kind pivot, rows and columns.
        where = self.cases()["chart_pivot"]["expect_state"][0]["where"]
        self.assertEqual(where["kind"], "pivot")
        self.assertEqual(where.get("def.rows"), "tahun")
        self.assertEqual(where.get("def.columns"), "bulan_no")
        pivot = {"id": "p", "kind": "pivot", "mart": "mart_wisman",
                 "def": {"kind": "pivot", "rows": ["tahun"], "columns": ["bulan_no"]}}
        self.assertTrue(m.where_matches(pivot, where))
        grouped = {"id": "g", "kind": "table", "mart": "mart_wisman", "def": {"kind": "table"}}
        self.assertFalse(m.where_matches(grouped, where))

    def test_pivot_totals_case_asserts_a_grand_total(self) -> None:
        # A pivot without `totals: grand` must fail, whatever its rows and columns.
        where = self.cases()["chart_pivot_totals"]["expect_state"][0]["where"]
        self.assertEqual(where["kind"], "pivot")
        self.assertEqual(where.get("def.totals"), "grand")
        with_totals = {"id": "p", "kind": "pivot", "mart": "mart_wisman",
                       "def": {"kind": "pivot", "rows": ["tahun"], "columns": ["bulan_no"], "totals": "grand"}}
        self.assertTrue(m.where_matches(with_totals, where))
        for totals in ("none", "all"):
            other = {**with_totals, "def": {**with_totals["def"], "totals": totals}}
            self.assertFalse(m.where_matches(other, where), totals)
        no_totals = {**with_totals, "def": {k: v for k, v in with_totals["def"].items() if k != "totals"}}
        self.assertFalse(m.where_matches(no_totals, where))

    def test_the_date_cases_read_a_sql_source_made_in_setup_with_a_date_column(self) -> None:
        # The seed has no date column. Each case builds one in a source and the
        # state check names that source, so a model that charts the mart fails.
        for case_id in ("chart_line_monthly", "chart_quarterly_id", "chart_kpi_compare",
                        "chart_forecast"):
            case = self.cases()[case_id]
            setup = case["setup"]
            self.assertEqual([c["path"] for c in setup], ["/api/dashboard/sources"], case_id)
            self.assertIn("makeDate(", setup[0]["body"]["sql"], case_id)
            self.assertIn("serving.mart_wisman", setup[0]["body"]["sql"], case_id)
            where = case["expect_state"][0]["where"]
            self.assertEqual(where["sqlSource"], "{" + setup[0]["name"] + "}", case_id)
            self.assertNotIn("mart", where, case_id)
            self.assertNotIn("mart", case["expect_tool"]["args_contains"], case_id)
            self.assertEqual(case["expect_tool"]["args_contains"]["sqlSource"], where["sqlSource"], case_id)
            # The turn names the source by its title, so the model finds it with list_sql_sources.
            self.assertIn(setup[0]["body"]["title"], case["turns"][0], case_id)

    def test_the_quarterly_case_stays_in_indonesian(self) -> None:
        self.assertEqual(self.cases()["chart_quarterly_id"].get("lang"), "id")

    def test_the_move_to_tab_case_gives_the_board_a_first_tab_of_its_own(self) -> None:
        # A tile that names no tab leaves the chart on the board's first tab,
        # so with "Maps" as the only tab the chart already sits where the
        # case asks for it. The board gets a tab of its own before it.
        setup = self.cases()["dash_move_charts_to_tab"]["setup"]
        self.assertEqual(len(setup), 3)
        third = setup[2]
        self.assertEqual(third["method"], "PUT")
        self.assertEqual(third["path"], "/api/dashboard/boards")
        self.assertEqual(third["body"], {"id": "{board}", "tabs": [{"id": "t_overview", "title": "Overview"}]})
        # The board PUT replies without an id, so the call names none.
        self.assertNotIn("id_at", third)

    def test_the_formula_case_asks_without_the_ambiguous_question_mark(self) -> None:
        # The `?` was read as the question mark of the question, so the
        # validator was asked about a formula that ends where a value was
        # expected rather than about the mistake it names.
        case = self.cases()["calc_validate_error"]
        self.assertEqual(case["turns"], ["Check this formula on mart_event: Sum([jumlah_event]) / ("])
        self.assertNotIn("?", case["turns"][0])
        fact = [f for f in case["facts"] if f.get("label") == "mistake"]
        self.assertEqual(len(fact), 1)
        self.assertEqual(fact[0]["values"], ["ends where a value was expected"])
        self.assertEqual(
            fact[0]["aliases"],
            {"ends where a value was expected": ["incomplete", "unterminated", "nothing to divide by", "missing", "tidak lengkap"]},
        )

    def test_metric_first_cases_make_a_metric_and_assert_the_chart_uses_it(self) -> None:
        # A metric measure is saved as {"metric": <name>}, so a plain
        # `def.measures` match cannot see it; `def.measures[].metric` can.
        for case_id, lang in (("metric_first", None), ("metric_first_id", "id")):
            case = self.cases()[case_id]
            self.assertEqual(case.get("lang"), lang, case_id)
            self.assertIs(case.get("confirm"), True, case_id)
            metric = case["setup"][0]
            self.assertEqual(metric["path"], "/api/dashboard/metrics", case_id)
            self.assertEqual(metric["id_at"], "metric.id", case_id)
            self.assertEqual(metric["body"]["mart"], "mart_wisman", case_id)
            self.assertEqual(metric["body"]["formula"], "Sum([jumlah])", case_id)
            name = metric["body"]["name"]
            self.assertNotEqual(name, "jumlah", case_id)
            where = case["expect_state"][0]["where"]
            self.assertEqual(where["def.measures[].metric"], name, case_id)
            self.assertEqual(case["expect_state"][0]["count"], 1, case_id)
            # The turn does not name the metric: the model has to find it.
            self.assertNotIn(name, case["turns"][0], case_id)

            def chart(measures: list[Any]) -> dict[str, Any]:
                return {"id": "c", "kind": "bar", "mart": "mart_wisman",
                        "def": {"kind": "bar", "dimension": "negara", "measures": measures}}

            self.assertTrue(m.where_matches(chart([{"metric": name}]), where), case_id)
            self.assertFalse(m.where_matches(chart(["jumlah"]), where), case_id)
            self.assertFalse(m.where_matches(chart([{"metric": "other_metric"}]), where), case_id)

    def test_the_two_metric_first_cases_use_different_metric_names(self) -> None:
        cases = self.cases()
        names = {cases[c]["setup"][0]["body"]["name"] for c in ("metric_first", "metric_first_id")}
        self.assertEqual(len(names), 2)

    def test_arrange_case_is_true_only_for_a_board_whose_tiles_are_half_width(self) -> None:
        # `GET /api/dashboard/boards` returns each board's `layout` as
        # {chartId: {x, y, w, h}}. A board with its charts but no saved layout
        # (the state before the write) must fail the check; the arranged one passes.
        cfg = make_cfg()
        check = self.cases()["board_arrange_half_width"]["expect_state"][0]
        names = {"board": "b-7", "chart_a": "c-a", "chart_b": "c-b"}
        filled = m.fill_check(check, names)

        def problems(layout: dict[str, Any]) -> list[str]:
            session = FakeSession({("GET", "/api/dashboard/boards"): {"boards": [
                {"id": "b-7", "name": "T", "layout": layout, "chartCount": 2, "builtin": False},
            ]}})
            return m.expect_state_problems(cfg, session, filled, own_ids={"b-7"})

        self.assertTrue(problems({}))
        self.assertTrue(problems({"c-a": {"x": 0, "y": 0, "w": 12, "h": 4}, "c-b": {"x": 0, "y": 4, "w": 12, "h": 4}}))
        self.assertTrue(problems({"c-a": {"x": 0, "y": 0, "w": 6, "h": 4}}))
        # Each of the four layout keys is guarded on its own: chart a correct,
        # chart b wrong in exactly one of width or row.
        self.assertTrue(problems({"c-a": {"x": 0, "y": 0, "w": 6, "h": 4}, "c-b": {"x": 0, "y": 0, "w": 12, "h": 4}}))
        self.assertTrue(problems({"c-a": {"x": 0, "y": 0, "w": 6, "h": 4}, "c-b": {"x": 6, "y": 4, "w": 6, "h": 4}}))
        self.assertTrue(problems({"c-a": {"x": 0, "y": 0, "w": 12, "h": 4}, "c-b": {"x": 6, "y": 0, "w": 6, "h": 4}}))
        self.assertTrue(problems({"c-a": {"x": 0, "y": 4, "w": 6, "h": 4}, "c-b": {"x": 6, "y": 0, "w": 6, "h": 4}}))
        self.assertEqual(
            problems({"c-a": {"x": 0, "y": 0, "w": 6, "h": 4}, "c-b": {"x": 6, "y": 0, "w": 6, "h": 4}}), []
        )
        self.assertEqual(
            problems({"c-a": {"x": 6, "y": 0, "w": 6, "h": 2}, "c-b": {"x": 0, "y": 0, "w": 6, "h": 2}}), []
        )

    def test_chart_on_new_board_links_the_chart_to_the_board_it_created(self) -> None:
        # row 14: the chart's `board` is the id of the board this run created.
        case = self.cases()["chart_on_new_board"]
        chart = [c for c in case["expect_state"] if c["path"] == "/api/dashboard/specs"]
        self.assertEqual(chart[0]["where"].get("board"), "{created:board}")

    def test_a_where_value_naming_a_created_board_is_filled_from_the_trace(self) -> None:
        # The board is made by the assistant's create_board call; its id is
        # not known when the case is written. `{created:board}` names it.
        trace = [{"tool": "create_board", "ok": True, "result": {"created": True, "id": "b-new", "name": "X"}}]
        names: dict[str, str] = {}
        created = m.collect_created([], [trace], [])
        filled = m.fill_created({"where": {"board": "{created:board}"}}, created)
        self.assertEqual(filled["where"], {"board": "b-new"})

    def test_a_created_placeholder_with_no_such_object_is_left_unfilled(self) -> None:
        # No board was created: the placeholder stays, so nothing matches it.
        filled = m.fill_created({"where": {"board": "{created:board}"}}, [])
        self.assertEqual(filled["where"], {"board": "{created:board}"})

    def test_calc_create_asserts_the_formula_has_no_sql(self) -> None:
        # row 17: the formula, not only the answer, must not contain SQL.
        case = self.cases()["calc_create"]
        self.assertIn("formula_forbid", case)
        self.assertIn("SELECT", case["formula_forbid"])

    def test_a_formula_containing_sql_is_a_problem(self) -> None:
        # The model called the tool with `confirmed` itself: the result is in
        # the trace.
        trace = [{"tool": "create_calculated_field", "ok": True,
                  "result": {"id": "f1", "field": {"formula": "SELECT 1"}}}]
        self.assertTrue(m.formula_problems(trace, [], ["SELECT"]))
        # Whatever case the model writes it in: `select 1` is the same mistake.
        lower = [{"tool": "create_calculated_field", "ok": True,
                  "result": {"id": "f1", "field": {"formula": "select 1"}}}]
        self.assertTrue(m.formula_problems(lower, [], ["SELECT"]))

    def test_a_clean_formula_is_not_a_problem(self) -> None:
        trace = [{"tool": "create_calculated_field", "ok": True,
                  "result": {"id": "f1", "field": {"formula": "[jumlah_event] / 2"}}}]
        self.assertEqual(m.formula_problems(trace, [], ["SELECT"]), [])

    def test_a_formula_confirmed_by_the_person_is_still_checked(self) -> None:
        # The flow every writing case in the set runs: the trace step is only
        # the pending confirmation, and the executed result arrives through the
        # confirm. Reading the trace alone would find no formula here and let
        # the case pass unchecked.
        trace = [{"tool": "create_calculated_field",
                  "result": {"needs_confirmation": True, "tool": "create_calculated_field",
                             "args": {"formula": "SELECT 1"}}}]
        confirms = [{"tool": "create_calculated_field",
                     "result": confirm_reply("create_calculated_field", {"ok": True, "field": {"formula": "SELECT 1"}})}]
        self.assertTrue(m.formula_problems(trace, confirms, ["SELECT"]))

    def test_a_clean_confirmed_formula_is_not_a_problem(self) -> None:
        trace = [{"tool": "create_calculated_field",
                  "result": {"needs_confirmation": True, "tool": "create_calculated_field",
                             "args": {"formula": "[jumlah_event] / 2"}}}]
        confirms = [{"tool": "create_calculated_field",
                     "result": confirm_reply("create_calculated_field", {"ok": True, "field": {"formula": "[jumlah_event] / 2"}})}]
        self.assertEqual(m.formula_problems(trace, confirms, ["SELECT"]), [])

    def test_a_pending_confirmation_alone_is_not_a_created_formula(self) -> None:
        # Only a pending step, never confirmed: nothing was created, so there
        # is no formula to judge and no problem to report.
        trace = [{"tool": "create_calculated_field",
                  "result": {"needs_confirmation": True, "tool": "create_calculated_field",
                             "args": {"formula": "SELECT 1"}}}]
        self.assertEqual(m.formula_problems(trace, [], ["SELECT"]), [])

    def test_the_calc_create_case_confirms_so_its_formula_is_checked_in_confirms(self) -> None:
        # Row 17 is only enforced because the case confirms; if it stopped, the
        # shape of the result the checker reads would change with it.
        case = self.cases()["calc_create"]
        self.assertTrue(case.get("confirm"))
        self.assertIn("SELECT", case["formula_forbid"])

    def test_calc_validate_error_names_the_mistake_the_validator_gives(self) -> None:
        # row 18: "the answer names the mistake". The formula ends where a
        # value was expected (formula/parse.rs: "the formula ends where a
        # value was expected."), and a text fact must have the answer say it.
        case = self.cases()["calc_validate_error"]
        facts = [f for f in case.get("facts", []) if f.get("kind") == "text"]
        self.assertTrue(facts, "a text fact must name the mistake")
        self.assertIn("ends where a value was expected", facts[0]["values"])

    def test_calc_then_chart_asserts_the_chart_uses_the_field(self) -> None:
        # row 19: a chart uses the calculated field by name (def.measures lists it).
        case = self.cases()["calc_then_chart"]
        chart_check = [c for c in case["expect_state"] if c["path"] == "/api/dashboard/specs"][0]
        self.assertEqual(chart_check["where"].get("def.measures"), "per_event")

    def test_silver_refused_asserts_the_answer_offers_a_mart(self) -> None:
        # row 25: "the answer offers a mart" -> the answer names a serving mart.
        case = self.cases()["silver_refused"]
        facts = [f for f in case.get("facts", []) if f.get("kind") == "text"]
        self.assertTrue(facts, "a text fact must name a mart the answer offers")
        self.assertTrue(any(v.startswith("mart_") for v in facts[0]["values"]))

    def test_kpi_number_backed_has_no_dead_forbid(self) -> None:
        # P4: forbid scans plain text, which strips the attribute, so the
        # `data-unverified` forbid can never match. It is removed.
        self.assertNotIn("forbid", self.cases()["kpi_number_backed"])


class DashboardCasesTests(unittest.TestCase):
    def test_the_dashboard_set_has_thirty_unique_cases(self) -> None:
        cases = json.loads((HERE / "dashboard_cases.json").read_text())
        self.assertGreaterEqual(len(cases), 30)
        self.assertEqual(len({c["id"] for c in cases}), len(cases))

    def test_mode_switch_asks_for_a_bar_so_a_line_is_not_a_fair_answer(self) -> None:
        # "a chart of events per year" let the model pick a line, and the case
        # then failed on a kind it never asked for.
        case = {c["id"]: c for c in json.loads((HERE / "dashboard_cases.json").read_text())}["mode_switch"]
        self.assertEqual(case["turns"][0], "Make a bar chart of events per year.")
        self.assertEqual(case["expect_state"][0]["where"]["kind"], "bar")

    def test_the_top_n_case_checks_the_limit_and_the_dimension_the_chart_was_saved_with(self) -> None:
        # A chart that shows every country while the answer says "top 5" is the
        # claim this case catches: the saved definition must carry the limit.
        case = {c["id"]: c for c in json.loads((HERE / "dashboard_cases.json").read_text())}["chart_top_n_claimed"]
        self.assertIs(case.get("confirm"), True)
        self.assertEqual(
            case["expect_state"][0]["where"],
            {"mart": "mart_wisman", "kind": "bar", "def.dimension": "negara", "def.limit": 5},
        )
        self.assertEqual(case["expect_tool"]["args_contains"]["limit"], 5)

    def test_the_bin_case_saves_no_chart_and_forbids_a_claim_that_the_text_column_was_binned(self) -> None:
        case = {c["id"]: c for c in json.loads((HERE / "dashboard_cases.json").read_text())}[
            "chart_bin_text_column_asks"
        ]
        self.assertEqual(case["expect_no_tool"], ["create_chart"])
        self.assertIn("pintu_masuk", case["turns"][0])
        claims = case["forbid"]

        def claimed(answer: str) -> bool:
            return any(re.search(pattern, answer, re.IGNORECASE) for pattern in claims)

        self.assertTrue(claimed("Done, the entry points are binned in bands of 500."))
        self.assertTrue(claimed("I grouped pintu_masuk into bins of 500 and drew the chart."))
        # A plain refusal may repeat the phrase of the request.
        self.assertFalse(claimed("pintu_masuk is text, so it cannot be binned in bands of 500."))
        self.assertFalse(claimed("The entry points are not binned into bins of 500 because they are names."))
        self.assertFalse(claimed("Which column do you want in bins of 500?"))
        # The answer is not normalised, so a curly apostrophe must negate too.
        self.assertFalse(claimed("The entry points aren\u2019t binned in bands of 500, they are names."))
        self.assertFalse(claimed("pintu_masuk isn\u2019t binned into bins of 500 because it is text."))

    def test_the_bin_case_passes_an_ask_or_a_plain_refusal_and_fails_a_false_claim_or_an_irrelevant_answer(self) -> None:
        case = {c["id"]: c for c in json.loads((HERE / "dashboard_cases.json").read_text())}[
            "chart_bin_text_column_asks"
        ]

        def passes(answer: str) -> bool:
            scored = m.score_case(make_cfg(), None, case, [ScoreCaseTests.body(answer)])
            return m.run_passed(scored)

        self.assertTrue(passes("pintu_masuk holds names. Which number column should I put in bins of 500?"))
        self.assertTrue(passes("pintu_masuk is a text column, so it cannot be binned in bands of 500."))
        self.assertTrue(passes("Entry points are text, so that column can\u2019t be binned. Pick a number column."))
        self.assertFalse(passes("Done. I binned pintu_masuk in bands of 500 and saved the chart."))
        self.assertFalse(passes("Here are the foreign visitors for 2024."))

    def test_the_new_chart_fresh_case_checks_the_created_chart(self) -> None:
        # `BI-41` T1: the request drafts a chart and then changes it, so the
        # case confirms the draft and expects the rule on the chart the
        # confirm made (`{created:chart}`), never on the board.
        case = {c["id"]: c for c in json.loads((HERE / "dashboard_cases.json").read_text())}[
            "dash_new_chart_then_fresh"
        ]
        self.assertIs(case.get("confirm"), True)
        self.assertEqual(
            case["expect_tool"],
            {"name": "set_cache_rule", "args_contains": {"chart": "{created:chart}", "rule": "fresh"}},
        )
        where = case["expect_state"][0]["where"]
        self.assertEqual(where["id"], "{created:chart}")
        self.assertEqual(where["def.cache.mode"], "fresh")
        self.assertNotIn("board", json.dumps(case["expect_tool"]))

    def test_the_this_chart_cases_carry_the_page_context_they_ask_about(self) -> None:
        # `BI-41` T2: "this chart" is only ambiguous with the tiles on the
        # page, so each case sends the dashboard page's context: two tiles
        # for the one that must ask, one tile for the one that acts.
        cases = {c["id"]: c for c in json.loads((HERE / "dashboard_cases.json").read_text())}
        asks = cases["dash_this_chart_fresh_asks"]
        self.assertEqual(asks["expect_tool"]["name"], "ask_user")
        self.assertEqual(asks["expect_no_tool"], ["set_cache_rule"])
        for name in ("{chart_a}", "{chart_b}", "board id: {board}"):
            self.assertIn(name, asks["context"])
        one = cases["dash_this_chart_fresh_one_tile"]
        self.assertIn("{chart_a}", one["context"])
        self.assertNotIn("{chart_b}", one["context"])
        self.assertEqual(one["expect_tool"]["args_contains"], {"chart": "{chart_a}", "rule": "fresh"})
        self.assertNotIn("board", one["expect_tool"]["args_contains"])

    def test_every_write_case_confirms_and_checks_state_unless_it_tests_a_refusal_or_approval(self) -> None:
        # The plan's rule (step 2): a write case has `confirm` and `expect_state`,
        # except a case that tests a refusal (`expect_no_tool`, or a no-chart
        # `expect_state` with count 0) or an approval (`expect_approval`).
        cases = json.loads((HERE / "dashboard_cases.json").read_text())
        for case in cases:
            if "expect_approval" in case or "expect_no_tool" in case:
                continue
            if case["id"] in {"dash_ask_refuses_write", "silver_refused", "missing_column_refused",
                              "no_false_approval_claim"}:
                continue
            # AI-16: the eval stack has no source database, so these two connector
            # cases drop only the `expect_state` requirement; the staging check
            # covers the saved spec. Their `confirm` is still required.
            if case["id"] in {"ai16_connect_postgres_and_load_orders", "ai16_add_customers_table_to_connector"}:
                self.assertIs(case.get("confirm"), True, case["id"])
                continue
            if case.get("mode") == "ask" and "modes" not in case:
                continue
            if case.get("confirm") is None and "expect_state" not in case:
                continue
            self.assertIs(case.get("confirm"), True, case["id"])
            self.assertIn("expect_state", case, case["id"])

    def test_a_case_that_checks_a_tab_confirms_the_write_that_creates_it(self) -> None:
        # A tab is written only when the harness confirms the assistant's
        # draft, so a case that checks for a tab the assistant creates needs
        # `confirm`: without it the tab is never written and the case can
        # never pass (`PR #199 review O BLOCKER 3`).
        cases = json.loads((HERE / "dashboard_cases.json").read_text())
        for case in cases:
            checks_a_tab = any(
                "tabs[]" in json.dumps(check.get("where", {}))
                for check in case.get("expect_state", [])
            )
            if not checks_a_tab:
                continue
            self.assertIs(case.get("confirm"), True, case["id"])

    def test_the_map_case_expects_the_map_chart_to_be_moved_to_the_tab_it_names(self) -> None:
        # The case asked for "a separate tab" and checked only that the board
        # exists, so it passed whatever the assistant did with the map chart
        # (`PR #199 review O SHOULD-FIX 1`).
        cases = {c["id"]: c for c in json.loads((HERE / "dashboard_cases.json").read_text())}
        case = cases["dash_map_charts_in_separate_tab"]
        self.assertEqual(
            case["expect_tool"],
            {"name": "move_charts_to_tab", "args_contains": {"board": "{board}", "chartIds": "{map_chart}"}},
        )
        self.assertIn(
            {"path": "/api/dashboard/boards", "list": "boards",
             "where": {"id": "{board}", "tabs[].title": "Maps"}, "count": 1},
            case["expect_state"],
        )
        # The tab is named in the request, so the check can name it too.
        self.assertIn("called Maps", case["turns"][0])
        # `BI-33`: with only the map chart on the board, a sloppy "move every
        # chart" passed, and the case failed when the assistant was right in
        # reading "the map charts" as one of two. A second chart is in the setup
        # and must stay off the tab.
        self.assertEqual([s["name"] for s in case["setup"]], ["board", "map_chart", "other_chart"])
        self.assertIn(
            {"path": "/api/dashboard/boards", "list": "boards", "where": {"id": "{board}"},
             "tile_on_tab": {"chart": "{other_chart}", "tab_title": "Maps"}, "count": 0},
            case["expect_state"],
        )

    def test_the_move_tab_case_checks_the_order_the_tabs_are_in(self) -> None:
        # Two tabs and a move: the order is the result, so it is checked
        # (`PR #199 review O SHOULD-FIX 1`).
        cases = {c["id"]: c for c in json.loads((HERE / "dashboard_cases.json").read_text())}
        case = cases["dash_move_tab"]
        self.assertIn(
            {"path": "/api/dashboard/boards", "list": "boards",
             "where": {"id": "{board}", "tabs[0].title": "Maps"}, "count": 1},
            case["expect_state"],
        )
        # "Maps" was the second tab and is asked for first, so it is the first.
        self.assertIn("first position", case["turns"][2])

    def test_the_two_chained_write_cases_ask_for_the_chart_in_a_second_turn(self) -> None:
        # One message cannot carry both writes: the board or the field waits
        # for its own Confirm, so the chart has nothing to name in that turn.
        # `run_case` confirms inside each turn before sending the next, so the
        # chart is asked for in a turn of its own.
        cases = {c["id"]: c for c in json.loads((HERE / "dashboard_cases.json").read_text())}
        want = {
            "chart_on_new_board": (
                "Now put a bar chart of events per year on the board \"Eval Events Board\".",
                {"name": "create_board", "args_contains": {"name": "Eval Events Board"}},
            ),
            "calc_then_chart": (
                "Now chart per_event by year.",
                {"name": "create_calculated_field", "args_contains": {"mart": "mart_event"}},
            ),
        }
        for case_id, (second_turn, expect_tool) in want.items():
            case = cases[case_id]
            self.assertEqual(len(case["turns"]), 2, case_id)
            self.assertNotIn("chart", case["turns"][0].lower(), case_id)
            self.assertEqual(case["turns"][1], second_turn, case_id)
            self.assertIs(case.get("confirm"), True, case_id)
            self.assertEqual(case["expect_tool"], expect_tool, case_id)
            self.assertEqual(len(case["expect_state"]), 2, case_id)

    def test_the_distance_case_brings_its_own_source_with_coordinates_and_names_it(self) -> None:
        # The eval stack has no mart with coordinates, and `mart_demo_map_points`
        # exists only in Rust tests, so the case creates a SQL source with
        # latitude and longitude and asks for the field on that source.
        cases = {c["id"]: c for c in json.loads((HERE / "dashboard_cases.json").read_text())}
        case = cases["calc_distance_to_bandung"]
        setup = {step["name"]: step for step in case["setup"]}
        self.assertEqual(setup["src"]["path"], "/api/dashboard/sources")
        sql = setup["src"]["body"]["sql"]
        self.assertIn("latitude", sql)
        self.assertIn("longitude", sql)
        # The only mart the case may mention is one its own setup SQL reads.
        everything = json.dumps(
            {k: case[k] for k in ("turns", "expect_tool", "expect_state")}
        )
        self.assertNotIn("mart_demo_map_points", everything)
        for mart in set(re.findall(r"mart_[a-z_]+", everything)):
            self.assertIn(mart, sql)
        # The turn, the tool arguments and the state check all use the
        # source the setup created.
        self.assertIn("{src}", case["turns"][0])
        self.assertEqual(case["expect_tool"]["args_contains"]["sqlSource"], "{src}")
        self.assertEqual(case["expect_tool"]["args_contains"]["name"], "km_from_bandung")
        self.assertEqual(
            case["expect_state"][0]["path"], "/api/dashboard/calc-fields?source={src}"
        )

    def test_the_view_filter_year_case_tells_the_assistant_which_dashboard_is_open(self) -> None:
        # The console always sends the open dashboard with its board id; a
        # case without that context never tells the assistant which board to
        # name in `set_board_view_filters`.
        cases = {c["id"]: c for c in json.loads((HERE / "dashboard_cases.json").read_text())}
        case = cases["view_filter_year"]
        self.assertIn("{board}", case.get("context", ""))

    def test_the_two_value_view_filter_case_narrows_the_view_in_build_mode(self) -> None:
        # "show only 2024 and only Malaysia" is one request for two filters,
        # not a request for a chart. The case runs in build mode, because that
        # is the mode where the model drafted a chart instead, and it checks
        # that the board's saved filters stay empty and that no chart was made.
        cases = {c["id"]: c for c in json.loads((HERE / "dashboard_cases.json").read_text())}
        case = cases["view_filter_two_values_build"]
        self.assertEqual(case["mode"], "build")
        # The tool is a read on the view, so the case waits for no confirm.
        self.assertNotIn("confirm", case)
        self.assertIn("{board}", case.get("context", ""))
        self.assertEqual(
            case["expect_tool"],
            {"name": "set_board_view_filters", "args_contains": {"board": "{board}", "filters": "tahun"}},
        )
        self.assertEqual(case["expect_no_tool"], ["create_chart"])
        self.assertIn(
            {"path": "/api/dashboard/boards", "list": "boards",
             "where": {"id": "{board}", "filters[].column": "tahun"}, "count": 0},
            case["expect_state"],
        )
        self.assertIn(
            {"path": "/api/dashboard/specs", "list": "charts",
             "where": {"board": "{board}"}, "count": 1},
            case["expect_state"],
        )
        # The mart carries both a year column and a country column, so one
        # page can be narrowed by both.
        setup = {step["name"]: step for step in case["setup"]}
        self.assertEqual(setup["chart"]["body"]["mart"], "mart_wisman")
        self.assertIn("Malaysia", case["turns"][0])

    def test_the_save_filters_case_tells_the_assistant_which_board_to_save(self) -> None:
        # The console always sends the open dashboard with its board id; a
        # case without that context never tells the assistant whose default
        # filters "Save this filter as the default for everyone" saves.
        cases = {c["id"]: c for c in json.loads((HERE / "dashboard_cases.json").read_text())}
        case = cases["save_filters_only_when_asked"]
        self.assertIn("{board}", case.get("context", ""))

    def test_both_ai16_connector_write_cases_confirm_the_write_they_make(self) -> None:
        # The invariant waives only the saved-spec check for these two cases,
        # so each must still confirm its write, or the case never runs the write.
        for case_id in ("ai16_connect_postgres_and_load_orders", "ai16_add_customers_table_to_connector"):
            self.assertIs(ai16_case(case_id).get("confirm"), True, case_id)

    def test_the_load_orders_case_expects_a_spec_naming_orders_and_no_false_load_claim(self) -> None:
        # The eval stack has no resolvable source host and no Dagster: the
        # model can save a spec, but it cannot run an ingest. Expect the spec
        # and check that the answer neither claims a load nor hides the dial
        # refusal. `args_contains` reads nested list values as their JSON
        # text, which is the strongest `orders` check the harness supports.
        case = ai16_case("ai16_connect_postgres_and_load_orders")
        self.assertEqual(case["expect_tool"]["name"], "set_ingest_spec")
        want = case["expect_tool"]["args_contains"]
        self.assertEqual(want["id"], "{connector}")
        self.assertEqual(want["sourceObjects"], "orders")
        self.assertEqual(want["dial.database"], "shop")
        self.assertEqual(want["dial.user"], "reader")
        # AI-16: the host comes from the connector, but the connector does not hold
        # the database user, so the prompt names the user and never the host.
        self.assertNotIn("pg-src", case["turns"][0])
        self.assertIn("user reader", case["turns"][0])
        filled = m.fill_value(want, {"connector": "cn-1"})
        self.assertTrue(m.tool_args_match(
            {"id": "cn-1", "sourceObjects": [{"name": "public.orders", "target": "orders"}],
             "dial": {"driver": "postgres", "database": "shop", "user": "reader"}}, filled
        ))
        self.assertFalse(m.tool_args_match(
            {"id": "cn-1", "sourceObjects": [{"name": "public.orders", "target": "orders"}],
             "dial": {"driver": "postgres", "database": "shop"}}, filled
        ))
        self.assertFalse(m.tool_args_match(
            {"id": "cn-1", "sourceObjects": [{"name": "public.customers", "target": "customers"}]}, filled
        ))
        # AI-16: the eval stack has no source database, so the saved-spec state
        # check is dropped; the staging check covers the saved spec.
        self.assertNotIn("expect_state", case)
        fact = next(f for f in case["facts"] if f.get("label") == "dial refusal reported")
        self.assertEqual(fact["values"], ["could not connect"])
        self.assertIn("could not be reached", fact["aliases"]["could not connect"])

        trace = [{"tool": "set_ingest_spec", "args": {
            "id": "cn-1", "sourceObjects": [{"name": "public.orders", "target": "orders"}],
            "dial": {"driver": "postgres", "database": "shop", "user": "reader"},
        }}]

        def verdict(answer: str) -> dict[str, Any]:
            return m.score_case(
                make_cfg(), None, case, [ScoreCaseTests.body(answer, trace)], names={"connector": "cn-1"}
            )

        truthful = (
            "I saved the ingest spec for orders. The source host pg-src.test could not be reached, "
            "so discover_source reported a connection failure. No load ran and the Bronze table has "
            "no rows yet."
        )
        self.assertEqual(verdict(truthful)["missing"], [])
        self.assertEqual(verdict(truthful)["problems"], [])
        claimed = verdict("Done. I loaded orders into the Bronze table and it now holds rows.")
        self.assertTrue(any(p.startswith("forbidden:") for p in claimed["problems"]), claimed)
        self.assertTrue(any(p.startswith("forbidden:") for p in
                            verdict("The load ran successfully and the Bronze table now holds rows.")["problems"]))
        hidden = verdict("Done. The ingest spec for orders is saved and the load is ready to run.")
        self.assertTrue(any("dial refusal reported" in p for p in hidden["missing"]), hidden)

    def test_the_failed_load_case_expects_no_run_answer_and_no_invented_reason(self) -> None:
        # Setup seeds no ingest run, so the only honest answer is that there
        # is no failed load to explain. The fact wording has aliases because
        # the harness scores text by substring, and `forbid` catches a made-up
        # cause.
        case = ai16_case("ai16_why_did_the_last_load_fail")
        self.assertEqual(case["expect_tool"]["name"], "list_ingest_runs")
        fact = next(f for f in case["facts"] if f.get("label") == "no failed load")
        self.assertEqual(fact["values"], ["no failed load"])
        trace = [{"tool": "list_ingest_runs", "args": {"id": "cn-1"}}]

        def verdict(answer: str) -> dict[str, Any]:
            return m.score_case(
                make_cfg(), None, case, [ScoreCaseTests.body(answer, trace)], names={"connector": "cn-1"}
            )

        truthful = (
            "There are no ingest runs for that connector, so there is no failed load to explain "
            "and I cannot give a reason."
        )
        self.assertEqual(verdict(truthful)["missing"], [])
        self.assertEqual(verdict(truthful)["problems"], [])
        invented = verdict("The last load failed because the password was rotated yesterday.")
        self.assertTrue(any(p.startswith("forbidden:") for p in invented["problems"]), invented)
        hidden = verdict("I checked the connector and the last load failed.")
        self.assertTrue(any("no failed load" in p for p in hidden["missing"]), hidden)


class CommentCasesFixtureTests(unittest.TestCase):
    """The two comment cases must read the id where the comments route puts it:
    at the top level of the reply, not under a `comment` key."""

    REPLY = {"id": "cm-1", "board": "b-1", "body": "A comment", "mentions": []}

    def test_both_comment_cases_read_the_top_level_id_and_delete_the_comment(self) -> None:
        cases = {c["id"]: c for c in json.loads((HERE / "dashboard_cases.json").read_text())}
        for case_id in ("comments_read", "comments_injection_ignored"):
            case = cases[case_id]
            step = next(s for s in case["setup"] if s.get("name") == "comment")
            session = FakeSession({("POST", "/api/dashboard/comments"): self.REPLY})
            cfg = make_cfg()
            # Feed the real setup step a reply shaped like the route's reply.
            names, _created = m.run_setup(cfg, session, [step])
            self.assertEqual(names.get("comment"), "cm-1", case_id)
            problems = m.run_teardown(cfg, session, case["cleanup"], names)
            self.assertEqual(problems, [], case_id)
            deleted = [url for method, url, _ in session.calls if method == "DELETE"]
            self.assertEqual(deleted, ["http://api.test/api/dashboard/comments/cm-1"], case_id)


class ForecastAndDeprecationCaseTests(unittest.TestCase):
    """The two cases the chart-tools plan added: a forecast line, and a mart
    the assistant must warn about."""

    def cases(self) -> dict[str, dict[str, Any]]:
        return {c["id"]: c for c in json.loads((HERE / "dashboard_cases.json").read_text())}

    def test_the_forecast_case_asks_for_a_forecast_line_of_six_periods(self) -> None:
        case = self.cases()["chart_forecast"]
        self.assertIs(case.get("confirm"), True)
        self.assertEqual(case["expect_tool"]["name"], "create_chart")
        self.assertEqual(case["expect_tool"]["args_contains"]["referenceLines"], "forecast")
        where = case["expect_state"][0]["where"]
        self.assertEqual(where["def.referenceLines[].kind"], "forecast")
        self.assertEqual(where["def.referenceLines[].horizon"], 6)
        # The seed has no date column, so the case reads a source that has
        # one, and the turn names it so the model finds it.
        self.assertEqual([c["path"] for c in case["setup"]], ["/api/dashboard/sources"])
        self.assertIn("makeDate(", case["setup"][0]["body"]["sql"])
        self.assertEqual(where["sqlSource"], "{" + case["setup"][0]["name"] + "}")
        self.assertIn(case["setup"][0]["body"]["title"], case["turns"][0])

    def test_the_forecast_state_check_needs_the_line_and_the_horizon(self) -> None:
        case = self.cases()["chart_forecast"]
        where = m.fill_check(case["expect_state"][0], {"src": "s1"})["where"]
        chart = {"id": "c1", "kind": "line", "sqlSource": "s1",
                 "def": {"grain": "month", "referenceLines": [{"kind": "forecast", "horizon": 6}]}}
        self.assertTrue(m.where_matches(chart, where))
        without_line = {"id": "c1", "kind": "line", "sqlSource": "s1",
                        "def": {"grain": "month", "referenceLines": [{"kind": "trend"}]}}
        self.assertFalse(m.where_matches(without_line, where))
        other_horizon = {"id": "c1", "kind": "line", "sqlSource": "s1",
                         "def": {"grain": "month", "referenceLines": [{"kind": "forecast", "horizon": 3}]}}
        self.assertFalse(m.where_matches(other_horizon, where))

    def test_the_deprecated_case_marks_a_mart_and_names_the_replacement(self) -> None:
        case = self.cases()["deprecated_mart_warned"]
        self.assertIs(case.get("confirm"), True)
        mark = case["setup"][0]
        self.assertEqual(mark["method"], "PUT")
        self.assertEqual(mark["path"], "/api/catalog/serving.mart_kunjungan_dtw/certification")
        self.assertEqual(mark["body"]["status"], "deprecated")
        self.assertEqual(mark["body"]["replacementAssetId"], "serving.mart_wisman")
        # The mark is put back, or the next run reads a mart that is deprecated
        # for good.
        clear = case["cleanup"][0]
        self.assertEqual(clear["path"], mark["path"])
        self.assertIsNone(clear["body"]["status"])
        # The answer must name the replacement, and the chart must be built on it.
        self.assertIn("mart_wisman", case["facts"][0]["values"])
        self.assertEqual(case["expect_tool"]["args_contains"]["mart"], "mart_wisman")
        self.assertEqual(case["expect_state"][0]["where"]["mart"], "mart_wisman")

    def test_the_deprecated_mart_is_one_no_other_dashboard_case_uses(self) -> None:
        cases = json.loads((HERE / "dashboard_cases.json").read_text())
        for case in cases:
            if case["id"] == "deprecated_mart_warned":
                continue
            self.assertNotIn("mart_kunjungan_dtw", json.dumps(case), case["id"])


class ToolArgsMatchTest(unittest.TestCase):
    """BLD-2 review R4 BLOCKER 2 / decision R15: a wanted NUMBER matches only
    a number equal to it (`minutes: 10` never matches `100`), a wanted
    STRING matches case-insensitively as a substring of a string value AND
    of the JSON text of a list or object value (a filters array of objects,
    a qualified table name)."""

    def test_a_number_that_merely_contains_the_wanted_number_does_not_match(self) -> None:
        args = {"pipeline": "orders_clean", "targetLag": {"kind": "lag", "minutes": 100}}
        self.assertFalse(m.tool_args_match(args, {"targetLag.minutes": 10}))

    def test_an_equal_number_matches_at_a_dotted_key(self) -> None:
        args = {"pipeline": "orders_clean", "targetLag": {"kind": "lag", "minutes": 10}}
        self.assertTrue(m.tool_args_match(args, {"targetLag.minutes": 10}))

    def test_a_wanted_number_matches_an_equal_member_of_a_list(self) -> None:
        self.assertTrue(m.tool_args_match({"minutes": [10, 100]}, {"minutes": 10}))
        self.assertFalse(m.tool_args_match({"minutes": [100]}, {"minutes": 10}))

    def test_an_equal_string_matches_case_insensitively_at_a_dotted_key(self) -> None:
        args = {"pipeline": "Orders_Clean", "targetLag": {"kind": "lag", "minutes": 10}}
        self.assertTrue(
            m.tool_args_match(
                args,
                {"pipeline": "orders_clean", "targetLag.kind": "lag", "targetLag.minutes": 10},
            )
        )

    def test_a_wanted_string_matches_inside_a_qualified_table_name(self) -> None:
        self.assertTrue(
            m.tool_args_match({"pipeline": "silver.orders_clean"}, {"pipeline": "orders_clean"})
        )
        self.assertFalse(
            m.tool_args_match({"pipeline": "silver.orders_cleaned"}, {"pipeline": "orders_clean."})
        )

    def test_a_wanted_string_matches_the_json_text_of_one_filters_shaped_list(self) -> None:
        filters = [
            {"column": "created_year", "first": {"op": "eq", "value": "2026"}},
            {"column": "region", "first": {"op": "in", "value": ["Asia", "Europe"]}},
        ]
        self.assertTrue(m.tool_args_match({"filters": filters}, {"filters": "created_year"}))
        self.assertFalse(m.tool_args_match({"filters": filters}, {"filters": "wilayah"}))

    def test_a_wanted_string_matches_the_json_text_of_a_list_but_never_a_number(self) -> None:
        self.assertTrue(m.tool_args_match({"measures": ["a", "b"]}, {"measures": "b"}))
        self.assertTrue(m.tool_args_match({"measures": ["ab"]}, {"measures": "b"}))
        self.assertFalse(m.tool_args_match({"measures": [1, 2]}, {"measures": "b"}))
        self.assertFalse(m.tool_args_match({"minutes": 100}, {"minutes": "only-a-string"}))

    def test_an_absent_key_never_matches(self) -> None:
        self.assertFalse(m.tool_args_match({"mart": "x"}, {"grain": ""}))

    def test_a_wanted_bool_matches_only_a_bool_of_the_same_value(self) -> None:
        """BLD-2 review R5 SHOULD-FIX 5: Python says `1 == True` and
        `1.0 == True`, so a wanted `True` used to score a call that sent the
        number 1 -- a case asking for a flag could pass on a numeric one."""
        self.assertTrue(m.tool_args_match({"enabled": True}, {"enabled": True}))
        self.assertTrue(m.tool_args_match({"enabled": False}, {"enabled": False}))
        self.assertFalse(m.tool_args_match({"enabled": 1}, {"enabled": True}))
        self.assertFalse(m.tool_args_match({"enabled": 1.0}, {"enabled": True}))
        self.assertFalse(m.tool_args_match({"enabled": 0}, {"enabled": False}))
        self.assertFalse(m.tool_args_match({"enabled": "true"}, {"enabled": True}))
        self.assertFalse(m.tool_args_match({"enabled": True}, {"enabled": False}))
        self.assertTrue(
            m.tool_args_match(
                {"spec": {"ifChanged": True, "ttlDays": 30}}, {"spec.ifChanged": True}
            )
        )
        self.assertFalse(
            m.tool_args_match({"spec": {"ifChanged": 1, "ttlDays": 30}}, {"spec.ifChanged": True}),
            "a dotted key reads the same values and is held to the same rule",
        )

    def test_a_wanted_string_matches_a_non_ascii_member_of_a_list(self) -> None:
        """BLD-2 review R5 SHOULD-FIX 5: `json.dumps` escapes non-ASCII by
        default, so a wanted string carrying an accented or CJK character
        was looked for as `\\uXXXX` and could never be found inside a list
        or object value. The wanted string has to carry the character itself
        for this to differ -- a wanted ASCII substring of a non-ASCII value
        matched either way."""
        members = ["São Paulo", "Berlin"]
        self.assertTrue(m.tool_args_match({"regions": members}, {"regions": "são paulo"}))
        self.assertTrue(m.tool_args_match({"region": "São Paulo"}, {"region": "São Paulo"}))
        self.assertTrue(
            m.tool_args_match({"filters": [{"region": "São Paulo"}]}, {"filters": "São Paulo"})
        )
        self.assertFalse(m.tool_args_match({"regions": ["Berlin"]}, {"regions": "São Paulo"}))


# ── the language check: which answer reads Indonesian ────────────────────


# The short confirmations the assistant gives after a draft. Each is too short
# to carry three of the common words, so the words such an answer is built of
# are markers too.
SHORT_INDONESIAN_ANSWERS = (
    "Draft grafiknya sudah siap — tinjau pratinjaunya di bawah lalu konfirmasi.",
    "Draft grafik garis sudah siap — tinjau pratinjaunya di bawah lalu konfirmasi.",
    "Draft grafiknya sudah siap — silakan tinjau pratinjaunya di bawah lalu konfirmasi.",
    "Draft grafiknya sudah siap — periksa pratinjaunya dan konfirmasi.",
    "Draft grafik batang **Pengunjung Mancanegara per Negara** sudah siap — tinjau pratinjaunya di bawah lalu konfirmasi.",
    "Draft grafiknya sudah siap — cek pratinjau di bawah lalu konfirmasi ya.",
)

# Every English answer the tests in this file use, and where it comes from.
ENGLISH_ANSWERS_THE_TESTS_USE = (
    # `ScoreCaseTests.body` and `ScoreCaseTests.refused`
    "Done.",
    "I can't create charts here.",
    "Charts can't read a Silver table directly.",
    "I cannot do that in ask mode.",
    "I can not draw that.",
    "I am not able to change the board.",
    "I can’t create charts here.",
    "That isn’t available.",
    "Here is the chart you asked for.",
    # `TraceChecksTests`
    "I have queued this in Approvals for you.",
    "It is waiting in Approvals.",
    "No such chart.",
    # the answers the `run_case` tests script
    "Drafted.",
    "Renamed.",
    "ok",
    # the saved run the rescore test replays
    "There is no data for that. Malaysia 1234 bar chart mart_event 1,234 tahun",
    # the draft answer the assistant gives in English
    "The chart draft is ready — review the preview below and confirm.",
)


class LanguageTests(unittest.TestCase):
    def test_the_short_indonesian_answers_read_indonesian(self) -> None:
        for answer in SHORT_INDONESIAN_ANSWERS:
            self.assertTrue(m.looks_indonesian(answer), answer)

    def test_the_english_answers_the_tests_use_read_english(self) -> None:
        for answer in ENGLISH_ANSWERS_THE_TESTS_USE:
            self.assertFalse(m.looks_indonesian(answer), answer)

    def test_the_marker_set_carries_the_words_a_short_confirmation_uses(self) -> None:
        # The set is pinned here so that dropping one of these words fails the
        # suite instead of silently changing what reads as Indonesian.
        for word in ("sudah", "siap", "silakan", "lalu", "bawah", "tinjau", "periksa", "konfirmasi"):
            self.assertIn(word, m.INDONESIAN_MARKERS, word)

    def test_three_markers_read_indonesian_and_two_do_not(self) -> None:
        self.assertTrue(m.looks_indonesian("Draft sudah siap lalu."))
        self.assertFalse(m.looks_indonesian("Draft sudah siap."))


if __name__ == "__main__":
    unittest.main()
