#!/usr/bin/env python3
"""Tests for scripts/heavy_lane_sizing.py with synthetic logs.

    python -m pytest -q scripts/heavy_tests/test_heavy_lane_sizing.py
"""

from __future__ import annotations

import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import heavy_lane_sizing as sizing  # noqa: E402

NOW = 1_800_000_000.0


def row(tree, enq, start, end, weight=1, cls=0, **extra):
    return {"tree_lane": tree, "tree_class": cls, "weight": weight, "t_enq": int(enq * 1000),
            "t_start": int(start * 1000), "t_end": int(end * 1000),
            "lane_wait_s": start - enq, **extra}


def active(*ids, ts=NOW):
    return {"v": 1, "ts": ts, "waiting": 0,
            "trees": [{"id": i, "started": ts - 100, "last_request": ts} for i in ids]}


class Base(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        patch = mock.patch.dict(os.environ)
        patch.start()
        self.addCleanup(patch.stop)
        os.environ.pop(sizing.MODE_ENV, None)

    def log(self, rows):
        (self.dir / "log.jsonl").write_text("".join(json.dumps(r) + "\n" for r in rows),
                                            encoding="utf-8")

    def compute(self, trees=None, now=NOW, capacity=4):
        return sizing.compute(self.dir, capacity=capacity, vip_weight=0, active=trees, now=now)

    def shadow(self):
        return sizing.read_jsonl_rows(self.dir / sizing.SHADOW_FILE)

    def big_trees(self, n=4, wait=0.0):
        """n finished trees whose class-0 demand peaks at 3."""
        rows = []
        for i in range(n):
            at = NOW - 3600 + i * 100
            rows.append(row(f"t{i}", at, at + wait, at + wait + 10, weight=2))
            rows.append(row(f"t{i}", at + 1, at + wait + 1, at + wait + 9, weight=1))
            rows.append(row(f"t{i}", at + 2, at + wait + 2, at + wait + 9, weight=2, cls=1))
        return rows


class Compute(Base):
    def test_no_history_is_fixed_with_fallbacks(self):
        got = self.compute()
        self.assertEqual(got, {"mode": "fixed", "lane_weight": 2,
                               "shadow": {"lane_weight": 2, "lane_count": 2},
                               "lend_idle_s": 120, "lane_idle_s": 1800})

    def test_dynamic_weight_counts_class_0_only_and_decides_only_in_auto(self):
        self.log(self.big_trees())
        got = self.compute()
        self.assertEqual((got["mode"], got["lane_weight"]), ("fixed", 2))
        self.assertEqual(got["shadow"], {"lane_weight": 3, "lane_count": 1})
        os.environ[sizing.MODE_ENV] = "shadow"
        self.assertEqual(self.compute()["lane_weight"], 2)
        os.environ[sizing.MODE_ENV] = "auto"
        self.assertEqual(self.compute()["lane_weight"], 3)

    def test_dynamic_weight_is_clamped_to_capacity(self):
        self.log(self.big_trees())
        self.assertEqual(self.compute(capacity=2)["shadow"]["lane_weight"], 2)

    def test_unknown_mode_and_failure_are_fixed(self):
        os.environ[sizing.MODE_ENV] = "dynamic"
        self.assertEqual(self.compute()["mode"], "fixed")
        os.environ[sizing.MODE_ENV] = "auto"
        with mock.patch.object(sizing, "_summary", side_effect=OSError):
            got = self.compute()
        self.assertEqual((got["mode"], got["lane_weight"]), ("fixed", 2))

    def test_idle_thresholds_are_p90_and_p95_of_the_gaps(self):
        rows, at = [], NOW - 80_000
        for gap in range(1, 101):
            rows.append(row("t", at, at + 5, at + 10))
            at += 10 + gap * 10
        rows.append(row("t", at, at, at + 10))
        self.log(rows)
        got = self.compute()
        self.assertEqual((got["lend_idle_s"], got["lane_idle_s"]), (900, 950))

    def test_time_with_a_request_queued_or_held_is_not_a_gap(self):
        rows = [sizing.normalize(row("t", NOW + a, NOW + b, NOW + c))
                for a, b, c in ((0, 50, 100), (10, 100, 130), (190, 190, 200))]
        self.assertEqual(sizing.idle_gaps(rows), [0.0, 60.0])

    def test_the_summary_is_cached(self):
        self.compute()
        self.log(self.big_trees())
        self.assertEqual(self.compute(now=NOW + 5)["shadow"]["lane_weight"], 2)
        later = NOW + sizing.CACHE_MAX_AGE_S + 1
        self.assertEqual(self.compute(now=later)["shadow"]["lane_weight"], 3)


class Shadow(Base):
    def test_one_row_per_admission_and_finish(self):
        self.compute(active("a"))
        self.compute(active("a", ts=NOW + 5), now=NOW + 5)
        self.log([row("a", NOW + 1, NOW + 2, NOW + 8, weight=2)])
        self.compute(active(ts=NOW + 10), now=NOW + 10)
        self.compute(active(ts=NOW + 15), now=NOW + 15)
        rows = self.shadow()
        self.assertEqual([r["event"] for r in rows], ["admitted", "finished"])
        self.assertEqual((rows[1]["D_observed"], rows[1]["duration_s"]), (2, 110.0))
        self.assertEqual((rows[1]["fixed_n"], rows[1]["dyn_n"], rows[1]["D_predicted"]), (2, 2, 2))

    def test_a_held_lock_writes_nothing(self):
        (self.dir / sizing.LOCK_FILE).write_text("", encoding="utf-8")
        self.compute(active("a"))
        self.assertEqual(self.shadow(), [])

    def test_missing_or_stale_active_finishes_nothing(self):
        self.compute(active("a"))
        self.compute(None, now=NOW + 5)
        self.compute(active(ts=NOW), now=NOW + 100)
        self.assertEqual([r["event"] for r in self.shadow()], ["admitted"])


class Canary(Base):
    def setUp(self):
        super().setUp()
        os.environ[sizing.MODE_ENV] = "auto"

    def test_slow_class_0_waits_revert_for_good(self):
        self.compute()
        self.log([row("a", NOW + i, NOW + i + 200, NOW + i + 210) for i in range(1, 25)])
        got = self.compute(now=NOW + 600)
        self.assertEqual((got["mode"], got["lane_weight"]), ("fixed", 2))
        self.assertEqual(self.compute(now=NOW + 30 * 86400)["mode"], "fixed")

    def test_longer_trees_revert(self):
        rows = [{"ts": NOW - 100 + i, "event": "finished", "tree": f"o{i}", "duration_s": 100}
                for i in range(5)]
        rows += [{"ts": NOW + 10 + i, "event": "finished", "tree": f"n{i}", "duration_s": 120}
                 for i in range(5)]
        self.compute()
        (self.dir / sizing.SHADOW_FILE).write_text(
            "".join(json.dumps(r) + "\n" for r in rows), encoding="utf-8")
        self.assertEqual(self.compute(now=NOW + 60)["mode"], "fixed")

    def test_unreadable_canary_state_is_fixed(self):
        (self.dir / sizing.CANARY_FILE).write_text("{", encoding="utf-8")
        self.assertEqual(self.compute()["mode"], "fixed")


if __name__ == "__main__":
    unittest.main()
