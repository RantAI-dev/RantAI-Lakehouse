"""Recognises the API's `ADM-5` switched-off answer and logs it once per process.

`ADM-5` D3 answers every route of a switched-off module with HTTP `404` and
the fixed body `{"error":"module_disabled","message":"This feature is
switched off on this installation."}`. Dagster schedules and sensors that
call a module's API must treat that answer as "nothing to do", not as a
broken installation: they log the reason once, skip the tick or job cleanly,
and retry normally when the operator switches the module back on.

This module is the one owner of the JSON check and the once-per-process log
mark, so every Dagster caller (`authored_factory.py`, `reupload_chain.py`,
`pipeline_events.py`, `alerts_run.py`, `gold_export.py`, `iceberg_sync.py`,
`agent_runs.py`) agrees on the shape and does not repeat the same warning on
every 30-second tick. It deliberately does not know which module owns which
route; the API's `error == "module_disabled"` answer is the contract.

Tests reset the once-per-process marks with [`reset_logged_for_tests`] so one
test's log does not hide the next test's. No network is used here.
"""

from __future__ import annotations

import logging
import threading
from typing import Any

import requests

MODULE_DISABLED_ERROR = "module_disabled"
MODULE_DISABLED_MESSAGE = "This feature is switched off on this installation."

_LOGGER = logging.getLogger(__name__)
_LOCK = threading.Lock()
_LOGGED: set[str] = set()


class ModuleDisabledError(Exception):
    """The API answered a switched-off module's route with D3's 404 body.

    Carries the feature name and request path so a caller's log line can
    name both without echoing anything from the response beyond the fixed
    error code.
    """

    def __init__(self, feature: str, path: str) -> None:
        self.feature = feature
        self.path = path
        super().__init__(f"{feature} is switched off on this installation")


def response_is_module_disabled(response: requests.Response) -> bool:
    """Whether `response` is D3's switched-off answer.

    True only for HTTP `404` whose JSON body is an object with
    `error == "module_disabled"`. Any other status, a non-JSON body, or a
    different 404 (a genuinely missing resource) returns false and keeps its
    normal failure path.
    """
    if getattr(response, "status_code", None) != 404:
        return False
    try:
        body = response.json()
    except ValueError:
        return False
    return isinstance(body, dict) and body.get("error") == MODULE_DISABLED_ERROR


def log_module_disabled_once(feature: str, path: str, log: Any = None) -> None:
    """Log that `feature` is switched off, at most once per process.

    `log` is a Dagster `context.log` (or a test double with `.warning`);
    when absent, the module logger is used (code-load callers such as
    `agent_runs._fetch_schedulable_employees` and
    `authored_factory._fetch_authored_pipelines` have no op context).
    """
    with _LOCK:
        if feature in _LOGGED:
            return
        _LOGGED.add(feature)
    message = (
        f"ADM-5: {feature} is switched off on this installation "
        f"(HTTP 404 {MODULE_DISABLED_ERROR} from {path}); skipping"
    )
    if log is not None and hasattr(log, "warning"):
        log.warning(message)
    else:
        _LOGGER.warning(message)


def reset_logged_for_tests() -> None:
    """Forget every once-per-process mark; unit tests call this in setUp."""
    with _LOCK:
        _LOGGED.clear()
