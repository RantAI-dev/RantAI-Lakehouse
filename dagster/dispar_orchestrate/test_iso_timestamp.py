"""Tests for the shared ISO `Z` timestamp parser (`BLD-28`).

The helper is used by `reupload_chain`, `maintenance`, and `cdc_apply`, so
these tests pin the shared timezone behaviour and each caller's preserved
null/error contract without network or Dagster I/O.
"""

from __future__ import annotations

import unittest
from datetime import datetime, timezone

import pyarrow as pa

from dispar_orchestrate import cdc_apply, maintenance, reupload_chain
from dispar_orchestrate.iso_timestamp import parse_iso_z_timestamp


class ParseIsoZTimestampTest(unittest.TestCase):
    def test_trailing_z_and_lowercase_z_parse_as_utc(self) -> None:
        expected = datetime(2026, 12, 19, 10, 30, 15, tzinfo=timezone.utc)
        self.assertEqual(parse_iso_z_timestamp("2026-12-19T10:30:15Z"), expected)
        self.assertEqual(parse_iso_z_timestamp("2026-12-19T10:30:15z"), expected)

    def test_naive_timestamp_is_interpreted_as_utc(self) -> None:
        parsed = parse_iso_z_timestamp("2026-12-19T10:30:15")
        self.assertEqual(parsed, datetime(2026, 12, 19, 10, 30, 15, tzinfo=timezone.utc))

    def test_explicit_offset_is_preserved(self) -> None:
        parsed = parse_iso_z_timestamp("2026-12-19T17:30:15+07:00")
        self.assertEqual(parsed, datetime(2026, 12, 19, 10, 30, 15, tzinfo=timezone.utc))
        self.assertEqual(parsed.utcoffset().total_seconds(), 7 * 3600)

    def test_reupload_chain_keeps_none_for_invalid_created_at(self) -> None:
        self.assertIsNone(reupload_chain._parse_trigger_created_at("not-a-timestamp"))
        parsed = reupload_chain._parse_trigger_created_at("2026-12-19T10:30:15Z")
        self.assertEqual(parsed, datetime(2026, 12, 19, 10, 30, 15, tzinfo=timezone.utc).timestamp())

    def test_cdc_coerce_parses_zoned_timestamp_string(self) -> None:
        field = pa.field("updated_at", pa.timestamp("us", tz="UTC"))
        parsed = cdc_apply._coerce("2026-12-19T10:30:15Z", field)
        self.assertEqual(parsed, datetime(2026, 12, 19, 10, 30, 15, tzinfo=timezone.utc))

    def test_maintenance_parsers_use_shared_z_handling(self) -> None:
        expected = datetime(2026, 12, 19, 10, 30, 15, tzinfo=timezone.utc)
        self.assertEqual(maintenance._parse_run_at("2026-12-19T10:30:15Z"), expected)
        self.assertIsNone(maintenance._parse_run_at("not-a-timestamp"))
        self.assertEqual(
            maintenance._parse_trino_timestamp("2026-12-19T10:30:15Z"),
            expected,
        )
        self.assertEqual(
            maintenance._parse_trino_timestamp("2026-12-19 10:30:15.000 UTC"),
            expected,
        )
