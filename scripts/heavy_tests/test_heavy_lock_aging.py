#!/usr/bin/env python3
"""Ticket #117: worktree-lock waiters are aged, so a low-priority waiter is not starved by a
stream of higher-priority arrivals. Pure ordering tests on `heavy._wkey_aged`."""

from __future__ import annotations

import importlib.util
import os
import unittest
from pathlib import Path
from unittest import mock

HEAVY = Path(__file__).resolve().parents[1] / "heavy.py"
NS = 1_000_000_000


def load():
    spec = importlib.util.spec_from_file_location("heavy_lock_aging_under_test", HEAVY)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class LockAgingTest(unittest.TestCase):
    def setUp(self):
        self.heavy = load()
        patch = mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_LOCK_AGE_S": "600"})
        patch.start()
        self.addCleanup(patch.stop)

    def test_fresh_waiters_keep_strict_priority(self):
        now = 10_000 * NS
        low = Path(f"3-{now - 5 * NS}-1")
        high = Path(f"1-{now - 1 * NS}-2")
        self.assertLess(self.heavy._wkey_aged(high, now), self.heavy._wkey_aged(low, now))

    def test_old_low_priority_waiter_overtakes_a_fresh_high_priority_one(self):
        now = 10_000 * NS
        old_low = Path(f"3-{now - 1300 * NS}-1")  # two 600 s steps: prio 3 -> 1
        fresh_high = Path(f"1-{now - 1 * NS}-2")
        self.assertLess(self.heavy._wkey_aged(old_low, now),
                        self.heavy._wkey_aged(fresh_high, now))

    def test_equal_priority_stays_fifo_and_never_below_zero(self):
        now = 10_000 * NS
        first = Path(f"0-{now - 9000 * NS}-1")
        second = Path(f"0-{now - 100 * NS}-2")
        self.assertLess(self.heavy._wkey_aged(first, now), self.heavy._wkey_aged(second, now))
        self.assertEqual(self.heavy._wkey_aged(first, now)[0], 0)

    def test_aging_off_when_step_is_zero(self):
        now = 10_000 * NS
        with mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_LOCK_AGE_S": "0"}):
            self.assertEqual(self.heavy._wkey_aged(Path(f"3-{now - 5000 * NS}-1"), now)[0], 3)


if __name__ == "__main__":
    unittest.main()
