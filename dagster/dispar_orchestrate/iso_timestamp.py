"""Shared parsing for ISO-8601 timestamps that may carry a trailing `Z`.

`BLD-28` (PR #819 Opus review): the re-upload chain sensor (`createdAt` from
the API), the maintenance job's Trino/run timestamps, and the CDC applier's
`ZonedTimestamp` values each parsed `Z`-suffixed ISO strings with their own
`datetime.fromisoformat(...replace("Z", "+00:00"))` variant. Keeping one
helper means a trailing `Z` (or lowercase `z`), an explicit offset, and a
naive timestamp all receive the same UTC interpretation everywhere.

This module parses only timestamps; it deliberately does not handle numeric
Unix epochs, fixed Trino `... UTC` rendering, or missing-value policy. Those
stay with the callers that own those wire formats.
"""

from __future__ import annotations

from datetime import datetime, timezone


def parse_iso_z_timestamp(value: str) -> datetime:
    """Parse an ISO-8601 timestamp into an aware `datetime`.

    A trailing `Z`/`z` is treated as UTC (`+00:00`), an explicit offset is
    preserved, and a naive timestamp is interpreted as UTC. Invalid text raises
    `ValueError` from `datetime.fromisoformat`.
    """
    text = f"{value[:-1]}+00:00" if value.endswith(("Z", "z")) else value
    parsed = datetime.fromisoformat(text)
    if parsed.tzinfo is None:
        parsed = parsed.replace(tzinfo=timezone.utc)
    return parsed
