#!/usr/bin/env python3
"""Tests for the queued waiter's back-off (ticket #1108): a non-head waiter polls at most every
0.5% of its command's estimate; no estimate, the head and the VIP lane keep the 50 ms poll."""

from __future__ import annotations

import importlib.util
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def _load(name: str):
    spec = importlib.util.spec_from_file_location(name, ROOT / "scripts" / f"{name}.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


hw = _load("heavy_wait")
BASE = 0.05


class WaiterCapTest(unittest.TestCase):
    def test_cap_is_exactly_half_a_percent_of_the_estimate(self):
        self.assertEqual(hw.waiter_cap(600.0), 600.0 * 0.005)
        self.assertEqual(hw.waiter_cap(40), 40 * 0.005)

    def test_no_history_has_no_cap(self):
        for est in (None, 0, -3, "x"):
            self.assertIsNone(hw.waiter_cap(est))

    def test_no_history_polls_at_50ms(self):
        bo = hw.WaiterBackoff(BASE, hw.waiter_cap(None))
        self.assertEqual([bo.next() for _ in range(5)], [BASE] * 5)


class WaiterBackoffTest(unittest.TestCase):
    def test_grows_and_never_exceeds_the_cap(self):
        cap = hw.waiter_cap(600.0)  # 3.0 s
        for r in (0.0, 0.5, 0.999999):
            bo = hw.WaiterBackoff(BASE, cap, rng=lambda r=r: r)
            seen = [bo.next() for _ in range(40)]
            self.assertLessEqual(max(seen), cap)
            self.assertGreater(seen[-1], seen[0])
        bo = hw.WaiterBackoff(BASE, cap, rng=lambda: 0.999999)
        self.assertEqual(max(bo.next() for _ in range(40)), cap)

    def test_cap_below_the_base_is_still_respected(self):
        cap = hw.waiter_cap(4.0)  # 20 ms
        bo = hw.WaiterBackoff(BASE, cap, rng=lambda: 0.999999)
        self.assertTrue(all(bo.next() <= cap for _ in range(10)))

    def test_head_is_not_backed_off(self):
        bo = hw.WaiterBackoff(BASE, hw.waiter_cap(600.0))
        for _ in range(10):
            bo.next()
        self.assertEqual([bo.next(head=True) for _ in range(3)], [BASE] * 3)

    def test_reaching_the_head_resets_to_50ms(self):
        bo = hw.WaiterBackoff(BASE, hw.waiter_cap(600.0), rng=lambda: 0.5)
        for _ in range(10):
            bo.next()
        self.assertGreater(bo.next(), BASE * 2)
        self.assertEqual(bo.next(head=True), BASE)
        self.assertEqual(bo.next(), BASE)  # restarts from the base, not from the grown value

    def test_reset_goes_back_to_base(self):
        bo = hw.WaiterBackoff(BASE, hw.waiter_cap(600.0), rng=lambda: 0.5)
        for _ in range(10):
            bo.next()
        bo.reset()
        self.assertEqual(bo.next(), BASE)


if __name__ == "__main__":
    unittest.main()
