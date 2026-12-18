"""dev_anomalies: in-flight detection (slow_inflight) and per-worktree drift streaks."""
from __future__ import annotations

import sys
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
import dev_anomalies as da  # noqa: E402
from test_dev_anomalies import T0, end, row, steady  # noqa: E402


def running(pid=111, worktree="C:/w/a", elapsed=0.0, now=0.0, **kw) -> dict:
    r = {"pid": pid, "argv": ["cargo", "build", "-p", "core"], "kind": "cargo", "worktree": worktree,
         "start": now - elapsed, "progress": {}}
    r.update(kw)
    return r


class InflightTests(unittest.TestCase):
    def baseline(self):
        rows = steady(15)  # run_s 105..107
        st, _ = da.evaluate(rows, None, end(rows))
        return st, end(rows)

    def test_inflight_run_far_above_baseline_alerts(self):
        st, now = self.baseline()
        job = running(elapsed=900.0, now=now)
        st, alerts = da.evaluate([], st, now, extras={"running": [job]})
        slow = [a for a in alerts if a["signal"] == "slow_inflight"]
        self.assertEqual(len(slow), 1)
        self.assertIn("C:/w/a", slow[0]["message"])
        self.assertIn("cargo build", slow[0]["message"])
        self.assertTrue(any(s["signal"] == "slow_inflight" and s["firing"] for s in st["signals"].values()))
        # the same job does not alert again on the next tick
        st, again = da.evaluate([], st, now + 60, extras={"running": [job]})
        self.assertEqual([a for a in again if a["signal"] == "slow_inflight"], [])

    def test_inflight_within_baseline_is_quiet(self):
        st, now = self.baseline()
        _, alerts = da.evaluate([], st, now, extras={"running": [running(elapsed=200.0, now=now)]})
        self.assertEqual(alerts, [])

    def test_inflight_needs_enough_samples(self):
        rows = steady(5)
        st, _ = da.evaluate(rows, None, end(rows))
        now = end(rows)
        _, alerts = da.evaluate([], st, now, extras={"running": [running(elapsed=9000.0, now=now)]})
        self.assertEqual(alerts, [])

    def test_inflight_resolves_when_the_job_ends(self):
        st, now = self.baseline()
        st, _ = da.evaluate([], st, now, extras={"running": [running(elapsed=900.0, now=now)]})
        st, _ = da.evaluate([], st, now + 30, extras={"running": []})
        self.assertFalse(any(s["signal"] == "slow_inflight" and s["firing"] for s in st["signals"].values()))

    def test_inflight_cpu_per_test_far_above_median(self):
        rows = [row(i, 100.0 + i % 3, tests_done=100) for i in range(15)]  # ~1 cpu-s per test
        st, _ = da.evaluate(rows, None, end(rows))
        now = end(rows)
        job = running(elapsed=100.0, now=now, progress={"cpu_s": 900.0, "tests_done": 100})
        _, alerts = da.evaluate([], st, now, extras={"running": [job]})
        slow = [a for a in alerts if a["signal"] == "slow_inflight"]
        self.assertEqual(len(slow), 1)
        self.assertIn("cpu_s", slow[0]["message"])

    def test_bad_running_record_is_ignored(self):
        st, now = self.baseline()
        _, alerts = da.evaluate([], st, now, extras={"running": [{"pid": 1}, "x", None]})
        self.assertEqual(alerts, [])


class WorktreeStreakTests(unittest.TestCase):
    def test_one_slow_worktree_fires_despite_fast_runs_elsewhere(self):
        rows = [row(i, 100.0 + i % 3, worktree="C:/w/b") for i in range(15)]
        n = 15
        for _ in range(3):  # worktree A is slow, B stays fast in between: the series streak resets
            rows.append(row(n, 400.0, worktree="C:/w/a"))
            rows.append(row(n + 1, 101.0, worktree="C:/w/b"))
            n += 2
        _, alerts = da.evaluate(rows, None, end(rows))
        drift = [a for a in alerts if a["signal"] == "build_drift"]
        self.assertEqual(len(drift), 1)
        self.assertIn("C:/w/a", drift[0]["series"])

    def test_all_worktrees_slow_speaks_once(self):
        rows = steady() + [row(15 + i, 400.0, worktree="C:/w/a") for i in range(6)]
        _, alerts = da.evaluate(rows, None, end(rows))
        self.assertEqual(len([a for a in alerts if a["signal"] == "build_drift"]), 1)


if __name__ == "__main__":
    unittest.main()
