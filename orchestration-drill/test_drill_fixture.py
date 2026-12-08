"""Deterministic tests for the disposable orchestration drill fixture."""

from __future__ import annotations

import unittest

from drill_fixture import aggregate_totals, compute_digest, rank_totals, select_window


class DrillFixtureTests(unittest.TestCase):
    def test_aggregate_totals_sums_duplicate_keys_and_strips_whitespace(self) -> None:
        entries = [
            (" beta ", 2),
            ("alpha", 3),
            ("beta", 5),
            ("alpha ", 4),
        ]
        self.assertEqual(aggregate_totals(entries), {"alpha": 7, "beta": 7})

    def test_aggregate_totals_rejects_empty_key(self) -> None:
        with self.assertRaises(ValueError):
            aggregate_totals([("   ", 1)])

    def test_select_window_returns_expected_slice(self) -> None:
        items = ["a", "b", "c", "d", "e"]
        self.assertEqual(select_window(items, 1, 3), ["b", "c", "d"])
        self.assertEqual(select_window(items, 3, 10), ["d", "e"])
        self.assertEqual(select_window(items, 0, 0), [])

    def test_select_window_rejects_negative_bounds(self) -> None:
        with self.assertRaises(ValueError):
            select_window(["a"], -1, 1)
        with self.assertRaises(ValueError):
            select_window(["a"], 0, -1)

    def test_compute_digest_is_order_independent(self) -> None:
        first = [("b", 2), ("a", 1), ("b", 3)]
        second = [("b", 3), ("b", 2), ("a", 1)]
        expected = "7f88c74a469424ac6f31ceff13dfb89d1bb1355de92b61ac870cd2ad6711794d"
        digest_first = compute_digest(first)
        digest_second = compute_digest(second)
        self.assertEqual(digest_first, digest_second)
        self.assertEqual(digest_first, expected)

    def test_rank_totals_orders_descending_with_alphabetical_tie_break(self) -> None:
        entries = [
            (" gamma ", 2),
            ("beta", 5),
            ("alpha", 3),
            ("alpha ", 2),
            ("delta", -1),
        ]
        self.assertEqual(
            rank_totals(entries),
            [("alpha", 5), ("beta", 5), ("gamma", 2), ("delta", -1)],
        )

    def test_rank_totals_respects_limit_and_empty_input(self) -> None:
        entries = [("c", 1), ("a", 4), ("b", 4)]
        self.assertEqual(rank_totals(iter(entries), limit=2), [("a", 4), ("b", 4)])
        self.assertEqual(rank_totals(entries, limit=0), [])
        self.assertEqual(rank_totals(entries, limit=10), [("a", 4), ("b", 4), ("c", 1)])
        self.assertEqual(rank_totals([]), [])

    def test_rank_totals_rejects_negative_limit_and_empty_key(self) -> None:
        with self.assertRaises(ValueError):
            rank_totals([("a", 1)], limit=-1)
        with self.assertRaises(ValueError):
            rank_totals([("   ", 1)])


if __name__ == "__main__":
    unittest.main()
