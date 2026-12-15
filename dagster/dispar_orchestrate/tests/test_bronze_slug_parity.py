"""Parity tests for the canonical Bronze table slug contract (`DATA-67`).

`lakehouse-api` (`bronze_inventory::bronze_slug`, `routes/uploads.rs`) and
`dispar_orchestrate` (`connector_catalog.bronze_slug`) must derive identical
catalog slugs from every Bronze table name; otherwise an uploaded or connector-
loaded table registered by Dagster would not match the slug derived directly
from Lakekeeper's `bronze` namespace. Both runtimes verify against the same
fixture in `ops/fixtures/bronze_slug_cases.json`.
"""

from __future__ import annotations

import json
import pathlib

from dispar_orchestrate.connector_catalog import bronze_slug

FIXTURE_PATH = pathlib.Path(__file__).resolve().parents[3] / "ops" / "fixtures" / "bronze_slug_cases.json"


def test_bronze_slug_matches_the_shared_fixture_for_every_case() -> None:
    cases = json.loads(FIXTURE_PATH.read_text(encoding="utf-8"))
    assert cases, "bronze_slug_cases.json must contain at least one test case"

    for case in cases:
        table_name = case["table_name"]
        expected_slug = case["expected_slug"]
        assert bronze_slug(table_name) == expected_slug, (
            f"bronze_slug({table_name!r}) produced {bronze_slug(table_name)!r}, "
            f"expected {expected_slug!r}"
        )
