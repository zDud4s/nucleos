#!/usr/bin/env python3
"""Unit tests for scripts/heavy_fastlane.py (pure fast-lane helpers)."""

from __future__ import annotations

import os
import sys
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import heavy_fastlane as fl  # noqa: E402

WT = "C:/w/a"


def row(run_s, argv=("cargo", "test", "-p", "core", "foo"), kind="test", wt=WT):
    return {"kind": kind, "argv": list(argv), "worktree": wt, "run_s": run_s}


class KeyTests(unittest.TestCase):
    def test_flags_dropped_filters_sorted(self):
        a = fl.shape_key("test", ["cargo", "test", "-p", "core", "b", "a", "--color", "never"], WT)
        b = fl.shape_key("test", ["cargo", "test", "--package=core", "a", "b"], WT)
        self.assertEqual(a, b)

    def test_differs_by_worktree_package_kind_filter(self):
        base = fl.shape_key("test", ["cargo", "test", "-p", "core", "x"], WT)
        self.assertNotEqual(base, fl.shape_key("test", ["cargo", "test", "-p", "core", "x"], "C:/w/b"))
        self.assertNotEqual(base, fl.shape_key("test", ["cargo", "test", "-p", "other", "x"], WT))
        self.assertNotEqual(base, fl.shape_key("clippy", ["cargo", "test", "-p", "core", "x"], WT))
        self.assertNotEqual(base, fl.shape_key("test", ["cargo", "test", "-p", "core", "y"], WT))

    def test_backslash_worktree_same(self):
        self.assertEqual(fl.shape_key("t", ["cargo", "test"], "C:\\w\\a\\"),
                         fl.shape_key("t", ["cargo", "test"], "C:/w/a"))


class PredictTests(unittest.TestCase):
    def key(self):
        return fl.row_key(row(1))

    def test_none_below_three(self):
        self.assertIsNone(fl.predict_run_s([row(5), row(6)], self.key()))

    def test_ignores_zero_and_other_keys(self):
        rows = [row(0), row(5), row(6, kind="clippy"), row(7), row(8)]
        self.assertEqual(fl.predict_run_s(rows, self.key()), 8.0)
        self.assertIsNone(fl.predict_run_s(rows[:3], self.key()))

    def test_uses_last_n_only(self):
        rows = [row(500)] + [row(10)] * 10
        self.assertEqual(fl.predict_run_s(rows, self.key()), 10.0)

    def test_p90(self):
        rows = [row(v) for v in (10, 20, 30)]
        self.assertEqual(fl.predict_run_s(rows, self.key()), 30.0)

    def test_bad_rows_skipped(self):
        rows = [{"run_s": "x"}, row(5), row(5), row(5)]
        self.assertEqual(fl.predict_run_s(rows, self.key()), 5.0)


class FastTests(unittest.TestCase):
    def test_threshold_default_and_env(self):
        with mock.patch.dict(os.environ, {}, clear=False):
            os.environ.pop("NUCLEOS_HEAVY_FAST_S", None)
            self.assertEqual(fl.fast_threshold_s(), 60.0)
            self.assertTrue(fl.is_fast(59.9))
            self.assertFalse(fl.is_fast(60.0))
        with mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_FAST_S": "20"}):
            self.assertFalse(fl.is_fast(30))
        with mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_FAST_S": "junk"}):
            self.assertEqual(fl.fast_threshold_s(), 60.0)

    def test_no_history_is_not_fast(self):
        self.assertFalse(fl.is_fast(None, 60))


class SlotTests(unittest.TestCase):
    def test_admissible_when_idle_and_disk_low(self):
        self.assertTrue(fl.fast_slot_admissible(40, 90, 0))

    def test_one_fast_at_most(self):
        self.assertFalse(fl.fast_slot_admissible(10, 90, 1))

    def test_disk_busy_blocks(self):
        self.assertFalse(fl.fast_slot_admissible(90, 90, 0))
        self.assertFalse(fl.fast_slot_admissible(95, 90, 0))

    def test_unknown_disk_refuses(self):
        self.assertFalse(fl.fast_slot_admissible(None, 90, 0))

    def test_ceiling_untouched(self):
        self.assertEqual(fl.CEILING, 6)
        self.assertEqual(fl.MAX_FAST_RUNNING, 1)


class OrderTests(unittest.TestCase):
    def test_fast_overtakes_queued_keeps_fifo(self):
        q = [("L1", 0), ("F1", 1), ("L2", 0), ("F2", 1)]
        out = fl.order_queue(q, lambda e: e[1] == 1)
        self.assertEqual([e[0] for e in out], ["F1", "F2", "L1", "L2"])
        self.assertEqual(q[0][0], "L1")  # input untouched

    def test_no_fast_no_change(self):
        q = ["a", "b", "c"]
        self.assertEqual(fl.order_queue(q, lambda e: False), q)


if __name__ == "__main__":
    unittest.main()
