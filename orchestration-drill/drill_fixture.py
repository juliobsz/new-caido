"""Deterministic disposable fixture for PR automation qualification drills.

This module is intentionally independent of any product implementation.
"""

from __future__ import annotations

import hashlib
from typing import Iterable, Sequence, TypeVar

T = TypeVar("T")


def aggregate_totals(entries: Iterable[tuple[str, int]]) -> dict[str, int]:
    """Sum integer amounts per normalized non-empty key in sorted key order.

    Keys are stripped of leading and trailing whitespace. Duplicate keys
    accumulate by addition. Empty or whitespace-only keys raise ValueError.
    """
    totals: dict[str, int] = {}
    for raw_key, amount in entries:
        cleaned = raw_key.strip()
        if not cleaned:
            raise ValueError("entry key must be non-empty")
        totals[cleaned] = totals.get(cleaned, 0) + amount
    return dict(sorted(totals.items()))


def select_window(items: Sequence[T], offset: int, limit: int) -> list[T]:
    """Return a deterministic slice of items[offset : offset + limit].

    Raises ValueError if offset or limit is negative.
    """
    if offset < 0:
        raise ValueError("offset must be non-negative")
    if limit < 0:
        raise ValueError("limit must be non-negative")
    return list(items[offset : offset + limit])


def compute_digest(entries: Iterable[tuple[str, int]]) -> str:
    """Compute a deterministic SHA-256 hex digest over aggregated totals."""
    totals = aggregate_totals(entries)
    payload = "".join(f"{key}={value}\n" for key, value in totals.items())
    return hashlib.sha256(payload.encode("utf-8")).hexdigest()


def rank_totals(
    entries: Iterable[tuple[str, int]],
    limit: int | None = None,
) -> list[tuple[str, int]]:
    """Return aggregated (key, total) pairs ranked by descending total.

    Ties are broken alphabetically by normalized key. When limit is provided,
    returns at most that many top entries; raises ValueError if limit is negative.
    """
    if limit is not None and limit < 0:
        raise ValueError("limit must be non-negative")
    totals = aggregate_totals(entries)
    ranked = sorted(totals.items(), key=lambda item: (-item[1], item[0]))
    if limit is None:
        return ranked
    return select_window(ranked, 0, limit)
