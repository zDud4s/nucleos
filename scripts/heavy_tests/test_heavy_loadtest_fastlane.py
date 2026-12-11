#!/usr/bin/env python3
"""The pure checks of scripts/heavy_loadtest_fastlane.py (spec 2026-12-06-broker-espera-agnostica,
acceptance 13-17). No broker, no processes: hand-made samples only, plus one read of a hand-written
state dir.
"""

from __future__ import annotations

import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import heavy_loadtest_fastlane as lt  # noqa: E402


def entry(eid: str, key: str | None, pid: int = 1) -> dict:
    return {"id": eid, "dedup_key": key, "pid": pid}


class FastWaitTests(unittest.TestCase):
    def test_p95_under_two_minutes_with_a_deep_queue_passes(self) -> None:
        r = lt.check_fast_wait([1, 20, 40, 60, 80, 100], 30)
        self.assertTrue(r["ok"])
        self.assertEqual(r["p95_wait_s"], 100)

    def test_slow_p95_shallow_queue_or_a_job_that_never_started_fails(self) -> None:
        self.assertFalse(lt.check_fast_wait([1, 130], 30)["ok"])
        self.assertFalse(lt.check_fast_wait([1, 2], 29)["ok"])
        self.assertFalse(lt.check_fast_wait([1, None], 30)["ok"])
        self.assertFalse(lt.check_fast_wait([], 30)["ok"])


class LongRunTests(unittest.TestCase):
    def test_five_percent_is_the_limit(self) -> None:
        self.assertTrue(lt.check_long_run([105, 105, 105], [100, 100, 100])["ok"])
        self.assertFalse(lt.check_long_run([106, 106, 106], [100, 100, 100])["ok"])
        self.assertTrue(lt.check_long_run([90], [100])["ok"])

    def test_an_empty_arm_fails(self) -> None:
        self.assertFalse(lt.check_long_run([], [100])["ok"])
        self.assertFalse(lt.check_long_run([100], [])["ok"])


class DiskTests(unittest.TestCase):
    def test_busy_disk_without_a_fast_job_is_not_the_lanes_doing(self) -> None:
        samples = [{"busy_pct": 99, "fast_running": 0}, {"busy_pct": 50, "fast_running": 1}]
        self.assertTrue(lt.check_disk(samples, 90)["ok"])

    def test_above_the_gate_with_a_fast_job_fails(self) -> None:
        r = lt.check_disk([{"busy_pct": 91, "fast_running": 1}], 90)
        self.assertFalse(r["ok"])
        self.assertEqual(r["violations"], 1)

    def test_nothing_observed_is_not_a_pass(self) -> None:
        self.assertFalse(lt.check_disk([{"busy_pct": 10, "fast_running": 0}], 90)["ok"])
        self.assertFalse(lt.check_disk([{"busy_pct": None, "fast_running": 1}], 90)["ok"])


class DuplicateTests(unittest.TestCase):
    def test_two_entries_with_one_key_are_a_duplicate(self) -> None:
        snap = {"queued": [entry("1-1", "k"), entry("2-2", "k")]}
        self.assertEqual(lt.duplicate_entries(snap["queued"]), ["k"])
        self.assertFalse(lt.check_no_duplicates([snap])["ok"])

    def test_one_entry_seen_twice_and_other_keys_are_fine(self) -> None:
        snap = {"queued": [entry("1-1", "k"), entry("1-1", "k"), entry("2-2", "other")]}
        self.assertTrue(lt.check_no_duplicates([snap])["ok"])

    def test_unstamped_or_empty_runs_fail(self) -> None:
        self.assertFalse(lt.check_no_duplicates([{"queued": [entry("1-1", None)]}])["ok"])
        self.assertFalse(lt.check_no_duplicates([{"queued": []}])["ok"])


class SupersededTests(unittest.TestCase):
    def test_new_result_or_explicit_superseded(self) -> None:
        old = [{"exit": 3, "stderr": ""}, {"exit": 76, "stderr": "heavy: superseded (exit 76)"}]
        self.assertTrue(lt.check_superseded(old, [{"exit": 3, "stderr": ""}], 3)["ok"])

    def test_silent_76_other_exits_and_a_wrong_new_exit_fail(self) -> None:
        new = [{"exit": 3, "stderr": ""}]
        for old in ({"exit": 76, "stderr": ""}, {"exit": 0, "stderr": ""},
                    {"exit": None, "stderr": ""}):
            self.assertFalse(lt.check_superseded([old], new, 3)["ok"], old)
        self.assertFalse(lt.check_superseded(new, [{"exit": 0, "stderr": ""}], 3)["ok"])
        self.assertFalse(lt.check_superseded([], new, 3)["ok"])


class QueuedLockTests(unittest.TestCase):
    def test_a_queued_pid_owning_a_lock_fails(self) -> None:
        snap = {"queued": [entry("1-7", "k", 7)], "lock_pids": [7], "held_pids": []}
        self.assertEqual(lt.queued_lock_holders(snap), [7])
        self.assertFalse(lt.check_no_queued_lock([snap])["ok"])

    def test_a_running_holder_or_an_admission_in_progress_is_fine(self) -> None:
        running = {"queued": [entry("1-7", "k", 7)], "lock_pids": [5], "held_pids": [5]}
        admitting = {"queued": [entry("1-7", "k", 7)], "lock_pids": [7], "held_pids": [7]}
        self.assertTrue(lt.check_no_queued_lock([running, admitting])["ok"])

    def test_never_seeing_a_queue_is_not_a_pass(self) -> None:
        self.assertFalse(lt.check_no_queued_lock([{"queued": []}])["ok"])


class StateReadTests(unittest.TestCase):
    def test_snapshot_reads_queue_waiters_locks_and_the_fast_lane(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            state = Path(tmp)
            for rel, rec in (("queue/1-100-7", {"pid": 7, "dedup_key": "a"}),
                             ("wt/h.waiters/1-200-8", {"pid": 8, "dedup_key": "b"}),
                             ("wt/h.lock", {"pid": 9}),
                             ("held/9", {"pid": 9, "lane": "fast"})):
                (state / rel).parent.mkdir(parents=True, exist_ok=True)
                (state / rel).write_text(json.dumps(rec), encoding="utf-8")
            snap = lt.snapshot(state)
        self.assertEqual(sorted(e["id"] for e in snap["queued"]), ["100-7", "200-8"])
        self.assertEqual(snap["lock_pids"], [9])
        self.assertEqual(snap["held_pids"], [9])
        self.assertEqual(snap["fast_running"], 1)


class ReportTests(unittest.TestCase):
    def test_passed_needs_every_check_and_ignores_info(self) -> None:
        self.assertTrue(lt.passed({"a": {"x": {"ok": True}, "info": {}}}))
        self.assertFalse(lt.passed({"a": {"x": {"ok": True}, "y": {"ok": False}}}))
        self.assertFalse(lt.passed({}))


if __name__ == "__main__":
    unittest.main()
