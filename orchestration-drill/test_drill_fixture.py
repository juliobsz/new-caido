"""Deterministic tests for the disposable orchestration drill fixture."""

from __future__ import annotations

import unittest

from drill_fixture import aggregate_totals, compute_digest, select_window


class DrillFixtureTests(unittest.TestCase):
    def test_aggregate_totals_sums_duplicate_keys_and_strips_whitespace(self) -> None:
        entries = [
            (" beta ", 2),
            ("alpha", 3),
            ("beta", 5),
            ("alpha ", 4),
        ]
        self.assertEqual(aggregate_totals(entries), {"alpha": 7, "beta": 7})

    def test_aggregate_totals_and_digest_accumulate_three_normalized_duplicates(self) -> None:
        first = [
            (" gamma", 2),
            ("gamma ", 3),
            ("  gamma  ", 4),
        ]
        reordered = [
            ("  gamma  ", 4),
            (" gamma", 2),
            ("gamma ", 3),
        ]
        self.assertEqual(aggregate_totals(first), {"gamma": 9})
        self.assertEqual(aggregate_totals(reordered), {"gamma": 9})
        self.assertEqual(compute_digest(first), compute_digest(reordered))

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


if __name__ == "__main__":
    unittest.main()
