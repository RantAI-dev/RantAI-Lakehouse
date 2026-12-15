#!/usr/bin/env python3
"""CI lint for OPS-41 (LH-GOV-6-04 / LH-EXTRA-14): fail the build if any
ClickHouse seed script (`scripts/seed-*.sql`) runs `TRUNCATE` or `DROP`
against product-state registry tables (`bronze_meta*`, `bronze_meta_sec*`,
or `ingest_run`).

# The defect this guards against (OPS-41)

`deploy-staging.yml` runs `scripts/seed-clickhouse.sh` on every deploy to
ensure demo tables exist. Historically, `scripts/seed-clickhouse.sql` ran
`TRUNCATE TABLE` on all six `lake.bronze_meta*` / `lake.bronze_meta_sec*`
registry tables before re-inserting demo rows, which silently wiped every
user-uploaded Bronze dataset from the catalog on every deploy.

Demo-only tables (`serving.*`, `silver.*`) may still be truncated and
refreshed on deploy; product-state registry tables must be preserved and
seeded idempotently (inserting only missing demo rows).

# What this script does

Scans every `scripts/seed-*.sql` file in the repository:

  1. Strips SQL line comments (`-- ...`) and block comments (`/* ... */`)
     while preserving line numbers so prose explaining this rule never
     causes a false positive.
  2. Splits the remaining SQL on `;` into individual statements, tracking
     each statement's starting line number.
  3. Fails with the file path, line number, and offending statement if any
     statement begins with `TRUNCATE` or `DROP` and references a protected
     registry identifier (`bronze_meta`, `bronze_meta_sec`, or `ingest_run`,
     case-insensitive, with or without database prefix or backticks).
  4. Fails closed if no `scripts/seed-*.sql` files are found.

# What this deliberately does NOT cover

- **Dynamic SQL executed outside `scripts/seed-*.sql`** (for example, shell
  one-liners in workflow files or Rust/Python code) is not scanned by this
  script.
- **`DELETE` or `ALTER TABLE ... DELETE` mutations** are not checked here;
  this guard specifically blocks destructive `TRUNCATE` and `DROP` DDL in
  seed scripts.
- **String-literal edge cases**: a single-quoted string containing `--` or
  `/*` inside a `TRUNCATE`/`DROP` statement is not expected in DDL; the
  comment stripper tracks single-quoted strings so `--` inside a normal
  `INSERT` string literal is preserved intact.
"""

from __future__ import annotations

import re
import sys
from dataclasses import dataclass
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPTS_DIR = REPO_ROOT / "scripts"
SEED_GLOB = "seed-*.sql"

DESTRUCTIVE_STMT_RE = re.compile(r"^\s*(TRUNCATE|DROP)\b", re.IGNORECASE)
PROTECTED_TARGET_RE = re.compile(
    r"(?<![A-Za-z0-9_])(bronze_meta(?:_sec)?|ingest_run)(?![A-Za-z0-9_])",
    re.IGNORECASE,
)


@dataclass(frozen=True)
class Violation:
    """One forbidden TRUNCATE/DROP statement found in a seed SQL file."""

    path: str
    line: int
    statement: str
    target: str


def strip_sql_comments(sql: str) -> str:
    """Remove `--` line comments and `/* ... */` block comments from SQL.

    Preserves newlines so line numbers in the returned string match the
    original file. Single-quoted string literals are passed through verbatim
    so `--` or `/*` inside data values are not treated as comments.
    """
    out: list[str] = []
    i = 0
    n = len(sql)
    in_single_quote = False

    while i < n:
        ch = sql[i]

        if in_single_quote:
            out.append(ch)
            if ch == "\\" and i + 1 < n:
                out.append(sql[i + 1])
                i += 2
                continue
            if ch == "'":
                if i + 1 < n and sql[i + 1] == "'":
                    out.append("'")
                    i += 2
                    continue
                in_single_quote = False
            i += 1
            continue

        if ch == "'":
            in_single_quote = True
            out.append(ch)
            i += 1
            continue

        if ch == "-" and i + 1 < n and sql[i + 1] == "-":
            while i < n and sql[i] != "\n":
                out.append(" ")
                i += 1
            continue

        if ch == "/" and i + 1 < n and sql[i + 1] == "*":
            out.append(" ")
            out.append(" ")
            i += 2
            while i < n:
                if sql[i] == "*" and i + 1 < n and sql[i + 1] == "/":
                    out.append(" ")
                    out.append(" ")
                    i += 2
                    break
                out.append("\n" if sql[i] == "\n" else " ")
                i += 1
            continue

        out.append(ch)
        i += 1

    return "".join(out)


def iter_statements(sql: str) -> list[tuple[int, str]]:
    """Split comment-stripped SQL into `(start_line, statement_text)` pairs."""
    stripped = strip_sql_comments(sql)
    statements: list[tuple[int, str]] = []
    buf: list[str] = []
    in_single_quote = False
    line = 1
    stmt_start_line: int | None = None

    i = 0
    n = len(stripped)
    while i < n:
        ch = stripped[i]

        if in_single_quote:
            buf.append(ch)
            if ch == "\n":
                line += 1
            if ch == "\\" and i + 1 < n:
                nxt = stripped[i + 1]
                buf.append(nxt)
                if nxt == "\n":
                    line += 1
                i += 2
                continue
            if ch == "'":
                if i + 1 < n and stripped[i + 1] == "'":
                    buf.append("'")
                    i += 2
                    continue
                in_single_quote = False
            i += 1
            continue

        if ch == "'":
            if stmt_start_line is None:
                stmt_start_line = line
            in_single_quote = True
            buf.append(ch)
            i += 1
            continue

        if ch == ";":
            stmt = "".join(buf).strip()
            if stmt and stmt_start_line is not None:
                statements.append((stmt_start_line, stmt))
            buf = []
            stmt_start_line = None
            i += 1
            continue

        if not ch.isspace() and stmt_start_line is None:
            stmt_start_line = line

        buf.append(ch)
        if ch == "\n":
            line += 1
        i += 1

    trailing = "".join(buf).strip()
    if trailing and stmt_start_line is not None:
        statements.append((stmt_start_line, trailing))

    return statements


def find_violations(sql: str, path: str | Path) -> list[Violation]:
    """Return every forbidden TRUNCATE/DROP statement in `sql`."""
    violations: list[Violation] = []
    path_str = str(path)

    for start_line, stmt in iter_statements(sql):
        if not DESTRUCTIVE_STMT_RE.match(stmt):
            continue
        target_match = PROTECTED_TARGET_RE.search(stmt)
        if target_match is None:
            continue
        collapsed = " ".join(stmt.split())
        violations.append(
            Violation(
                path=path_str,
                line=start_line,
                statement=collapsed,
                target=target_match.group(1),
            )
        )

    return violations


def iter_seed_files(scripts_dir: Path = SCRIPTS_DIR) -> list[Path]:
    """Return all `scripts/seed-*.sql` files in deterministic sorted order."""
    if not scripts_dir.is_dir():
        return []
    return sorted(p for p in scripts_dir.glob(SEED_GLOB) if p.is_file())


def main(scripts_dir: Path = SCRIPTS_DIR) -> int:
    seed_files = iter_seed_files(scripts_dir)
    if not seed_files:
        print(
            f"FAIL: no seed SQL files matched {scripts_dir / SEED_GLOB} "
            "(fail closed — verify the path before waiving).",
            file=sys.stderr,
        )
        return 1

    all_violations: list[Violation] = []
    for path in seed_files:
        try:
            display = path.relative_to(REPO_ROOT)
        except ValueError:
            display = path
        sql = path.read_text(encoding="utf-8")
        all_violations.extend(find_violations(sql, display))

    if all_violations:
        print(
            "FAIL: seed SQL must not TRUNCATE or DROP product-state registry "
            "tables (`bronze_meta*`, `bronze_meta_sec*`, `ingest_run`) "
            "(OPS-41 / LH-GOV-6-04 / LH-EXTRA-14):",
            file=sys.stderr,
        )
        for v in all_violations:
            print(
                f"  {v.path}:{v.line}: forbidden destructive statement "
                f"targeting `{v.target}`: {v.statement}",
                file=sys.stderr,
            )
        return 1

    print(
        f"OK: checked {len(seed_files)} seed SQL file(s); no TRUNCATE/DROP "
        "statements target bronze_meta, bronze_meta_sec, or ingest_run."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
