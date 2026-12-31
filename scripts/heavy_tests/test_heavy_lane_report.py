#!/usr/bin/env python3
"""Tests for scripts/heavy_lane_report.py with synthetic data.

    python -m pytest -q scripts/heavy_tests/test_heavy_lane_report.py
"""

from __future__ import annotations

import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import heavy_lane_report as report  # noqa: E402

NOW = 1_800_000_000.0
DAY = 86400


def req(tree, enq, start, end, weight=4, cls=0, lent=False, overrun=False):
    return {"tree": tree, "cls": cls, "weight": weight, "enq": enq, "start": start, "end": end,
            "wait": start - enq, "lent": lent, "overrun": overrun}


def tree(i, ended, duration, used=2, broker=2, waited=0):
    return {"id": f"t{i}", "created_at": ended - duration, "ended_at": ended,
            "lane_count_used": used, "lane_count_broker": broker, "lane_wait_s": waited}


def status(checks):
    return [c["status"] for c in checks]


class Acceptance(unittest.TestCase):
    def rows(self):
        # Back-to-back jobs filling the capacity for the last half of the window, each enqueued
        # 20 s before the one ahead of it ends.
        start = NOW - report.WINDOW_S / 2
        step = 1000
        rows = []
        for i in range(int(report.WINDOW_S / 2 / step)):
            at, following = start + i * step, start + (i + 1) * step
            rows.append(req("a", at - 20, at, following))
            # A non-owner waiting out each job keeps the queue non-empty, as saturation requires,
            # without entering the class-0 waits.
            rows.append(req("b", at, following, following, cls=1))
        return rows

    def trees(self, activated):
        before = [tree(i, activated - DAY - i, 1000) for i in range(5)]
        return before + [tree(10 + i, NOW - 100 - i, 900) for i in range(5)]

    def test_all_checks_pass(self):
        activated = NOW - report.WINDOW_S
        checks = report.acceptance(self.rows(), self.trees(activated), 4, activated, NOW)
        # Utilization is below 100 % only by the first request's 20 s in an empty queue.
        self.assertEqual(status(checks), ["pass"] * 6, checks)

    def test_missing_tree_fields_are_unknown_not_pass(self):
        trees = [{"id": "x", "created_at": NOW - 10}]
        checks = report.acceptance(self.rows(), trees, 4, NOW - report.WINDOW_S, NOW)
        self.assertEqual((checks[2]["status"], checks[5]["status"]), ("unknown", "unknown"))

    def test_no_data_is_unknown(self):
        self.assertEqual(status(report.acceptance([], None, 4, None, NOW)), ["unknown"] * 6)

    def test_divergent_long_wait_fails(self):
        trees = [tree(1, NOW - 10, 100, used=1, broker=2, waited=700)]
        self.assertEqual(report.acceptance([], trees, 4, None, NOW)[2]["status"], "fail")

    def test_lend_violation_needs_overrun_and_a_long_owner_wait(self):
        lent = req("b", 0, 0, 400, cls=2, lent=True, overrun=True)
        self.assertEqual(report.lend_violations([lent, req("a", 10, 300, 310)]), 1)
        self.assertEqual(report.lend_violations([lent, req("a", 10, 100, 110)]), 0)
        lent["overrun"] = False
        self.assertEqual(report.lend_violations([lent, req("a", 10, 300, 310)]), 0)


class Eligibility(unittest.TestCase):
    def shadow(self, predicted=2, observed=2, capacity=6, dyn_n=3):
        return [{"ts": NOW - 20 * DAY + i * 3600, "started": NOW - 20 * DAY + i * 3600 - 600,
                 "event": "finished", "tree": f"t{i}", "fixed_n": 2, "dyn_n": dyn_n,
                 "D_predicted": predicted, "D_observed": observed, "capacity": capacity,
                 "vip_weight": 0} for i in range(30)]

    def rows(self):
        return [req("z", NOW - 30 * DAY, NOW - 30 * DAY, NOW - 30 * DAY + 1, weight=1)]

    def test_eligible(self):
        checks = report.eligibility(self.shadow(), self.rows(), NOW)
        self.assertEqual(status(checks), ["pass"] * 5, checks)

    def test_bad_prediction_and_unsupported_lanes_fail(self):
        checks = report.eligibility(self.shadow(observed=4, dyn_n=4), self.rows(), NOW)
        self.assertEqual((checks[2]["status"], checks[4]["status"]), ("fail", "fail"))

    def test_nothing_recorded(self):
        self.assertEqual(status(report.eligibility([], [], NOW)),
                         ["fail", "fail", "unknown", "unknown", "unknown"])


class Trees(unittest.TestCase):
    def test_file_and_api(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "trees.json"
            path.write_text(json.dumps({"trees": [{"id": "a"}]}), encoding="utf-8")
            self.assertEqual(report.file_trees(path), [{"id": "a"}])

        class Client:
            def get(self, url, timeout):
                if url == "/trees/overview":
                    return {"trees": [{"id": "a"}, {"id": "b"}]}
                if url == "/trees/b":
                    raise OSError("down")
                return {"id": "a", "lane_wait_s": 1}

        self.assertEqual(report.fetch_trees(Client()),
                         [{"id": "a", "lane_wait_s": 1}, {"id": "b"}])


if __name__ == "__main__":
    unittest.main()
