#!/usr/bin/env python3
"""Unit tests for `ops/lint/check_seed_preserves_product_state.py` (OPS-41).

No network, no containers: the lint is a static check on `scripts/seed-*.sql`,
and these tests drive its parser and decision functions directly as well as
verifying the checked-in seed files. Run by CI's "Repo lints" job
(`python3 -m unittest discover -s ops/lint -p 'test_*.py'`).
"""

from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import check_seed_preserves_product_state as lint  # noqa: E402


class DestructiveStatementDetectionTest(unittest.TestCase):
    """TRUNCATE and DROP against protected registry tables must fail."""

    def test_truncate_on_bronze_meta_table_is_flagged(self) -> None:
        sql = "TRUNCATE TABLE lake.`bronze_meta.dataset_catalog`;\n"
        violations = lint.find_violations(sql, "scripts/seed-clickhouse.sql")
        self.assertEqual(len(violations), 1)
        self.assertEqual(violations[0].line, 1)
        self.assertEqual(violations[0].target, "bronze_meta")

    def test_truncate_on_bronze_meta_sec_table_is_flagged(self) -> None:
        sql = "\n\nTRUNCATE TABLE IF EXISTS lake.`bronze_meta_sec.dataset_sync`;\n"
        violations = lint.find_violations(sql, "scripts/seed-clickhouse.sql")
        self.assertEqual(len(violations), 1)
        self.assertEqual(violations[0].line, 3)
        self.assertEqual(violations[0].target, "bronze_meta_sec")

    def test_drop_on_bronze_meta_table_is_flagged(self) -> None:
        sql = "drop table if exists lake.`bronze_meta.dataset_column`;\n"
        violations = lint.find_violations(sql, "scripts/seed-clickhouse.sql")
        self.assertEqual(len(violations), 1)
        self.assertEqual(violations[0].target.lower(), "bronze_meta")

    def test_truncate_and_drop_on_ingest_run_are_flagged(self) -> None:
        sql = (
            "TRUNCATE TABLE lake.ingest_run;\n"
            "DROP TABLE IF EXISTS lake.`bronze_meta.ingest_run`;\n"
        )
        violations = lint.find_violations(sql, "scripts/seed-extra.sql")
        self.assertEqual(len(violations), 2)
        self.assertEqual(violations[0].line, 1)
        self.assertEqual(violations[0].target, "ingest_run")
        self.assertEqual(violations[1].line, 2)

    def test_multiline_truncate_statement_is_flagged_at_start_line(self) -> None:
        sql = (
            "-- header\n"
            "TRUNCATE\n"
            "  TABLE IF EXISTS\n"
            "  lake.`bronze_meta.dataset_catalog`;\n"
        )
        violations = lint.find_violations(sql, "scripts/seed-clickhouse.sql")
        self.assertEqual(len(violations), 1)
        self.assertEqual(violations[0].line, 2)


class SafeStatementsAndCommentsTest(unittest.TestCase):
    """Demo-table truncates, idempotent inserts, and comments must pass."""

    def test_truncate_on_serving_and_silver_tables_is_allowed(self) -> None:
        sql = (
            "TRUNCATE TABLE serving.mart_wisman;\n"
            "TRUNCATE TABLE silver.wisman_bulanan;\n"
        )
        self.assertEqual(lint.find_violations(sql, "scripts/seed-clickhouse.sql"), [])

    def test_create_and_insert_on_bronze_meta_tables_are_allowed(self) -> None:
        sql = (
            "CREATE TABLE IF NOT EXISTS lake.`bronze_meta.dataset_catalog` "
            "(slug String) ENGINE = ReplacingMergeTree ORDER BY slug;\n"
            "INSERT INTO lake.`bronze_meta.dataset_catalog` (slug) "
            "SELECT 'demo' WHERE 'demo' NOT IN "
            "(SELECT slug FROM lake.`bronze_meta.dataset_catalog`);\n"
        )
        self.assertEqual(lint.find_violations(sql, "scripts/seed-clickhouse.sql"), [])

    def test_comments_mentioning_truncate_and_bronze_meta_are_ignored(self) -> None:
        sql = (
            "-- Never TRUNCATE TABLE lake.`bronze_meta.dataset_catalog`;\n"
            "/* DROP TABLE lake.`bronze_meta_sec.dataset_sync`;\n"
            "   TRUNCATE TABLE ingest_run; */\n"
            "INSERT INTO lake.`bronze_meta.dataset_catalog` (slug) VALUES ('ok');\n"
        )
        self.assertEqual(lint.find_violations(sql, "scripts/seed-clickhouse.sql"), [])

    def test_comment_markers_inside_string_literals_do_not_break_parsing(self) -> None:
        sql = (
            "INSERT INTO serving.mart_wisman (negara) VALUES ('a -- b /* c */');\n"
            "TRUNCATE TABLE lake.`bronze_meta.dataset_catalog`;\n"
        )
        violations = lint.find_violations(sql, "scripts/seed-clickhouse.sql")
        self.assertEqual(len(violations), 1)
        self.assertEqual(violations[0].line, 2)


class MainAndCheckedInSeedFilesTest(unittest.TestCase):
    """CLI behavior and the checked-in `scripts/seed-*.sql` files."""

    def test_empty_scripts_directory_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            rc = lint.main(Path(tmp))
        self.assertEqual(rc, 1)

    def test_checked_in_seed_files_have_no_violations(self) -> None:
        seed_files = lint.iter_seed_files()
        self.assertGreater(len(seed_files), 0, "expected at least scripts/seed-clickhouse.sql")
        for path in seed_files:
            violations = lint.find_violations(path.read_text(encoding="utf-8"), path)
            self.assertEqual(violations, [], f"unexpected violations in {path}: {violations}")


if __name__ == "__main__":
    unittest.main()
