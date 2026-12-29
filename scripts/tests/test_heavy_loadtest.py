#!/usr/bin/env python3
"""scripts/heavy_loadtest.py helpers, with fakes: no cargo, no broker run, no real waiters."""

import json
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(SCRIPTS))

import heavy_loadtest as lt  # noqa: E402


class FakeProc:
    _next = 5000

    def __init__(self):
        FakeProc._next += 1
        self.pid = FakeProc._next
        self.ended = False

    def terminate(self):
        self.ended = True

    def wait(self, timeout=None):
        return 0


class FakeHeavy:
    @staticmethod
    def _prio_tag(prio):
        return str(prio)

    @staticmethod
    def proc_identity(pid):
        return True, 777


class Waiters(unittest.TestCase):
    def test_entries_created_and_removed(self):
        with tempfile.TemporaryDirectory() as d:
            procs = []

            def spawn():
                p = FakeProc()
                procs.append(p)
                return p

            with lt.SyntheticWaiters(Path(d), 60, spawn=spawn, heavy=FakeHeavy(),
                                     now_ns=lambda: 1000) as w:
                files = sorted((Path(d) / "queue").iterdir())
                self.assertEqual(len(files), 60)
                rec = json.loads(files[0].read_text())
                self.assertEqual(rec["ctime"], 777)
                self.assertTrue(files[0].name.endswith(f"-{rec['pid']}"))
                self.assertEqual(sorted(lt.live_queue_pids(Path(d))), sorted(w.pids))
            self.assertEqual(list((Path(d) / "queue").iterdir()), [])
            self.assertTrue(all(p.ended for p in procs))

    def test_synthetic_sorts_behind_real_entries(self):
        name, _ = lt.queue_entry(FakeHeavy(), 1, 1, 1000, 0)
        real = "2-1000-99"
        self.assertGreater(name, real)

    def test_zero_waiters(self):
        with tempfile.TemporaryDirectory() as d:
            with lt.SyntheticWaiters(Path(d), 0, heavy=FakeHeavy()) as w:
                self.assertEqual(w.pids, [])


class Sampling(unittest.TestCase):
    def test_cpu_and_rss_over_duration(self):
        t = [0.0]
        cpu = {1: 0.0, 2: 0.0}

        def clock():
            return t[0]

        def sleep(s):
            t[0] += s
            for k in cpu:
                cpu[k] += 0.01

        r = lt.sample_waiters(lambda: [1, 2], 120, 5, logical_cpus=4,
                              sampler=lambda p: (cpu[p], 10 * 1048576), clock=clock, sleep=sleep)
        self.assertEqual(r["waiters"], 2)
        self.assertEqual(r["rss_mb_max_each"], 10.0)
        self.assertEqual(r["rss_mb_total_max"], 20.0)
        self.assertAlmostEqual(r["cpu_s"], 0.48, places=2)
        # 0.48 CPU-seconds over 120 s on 4 CPUs
        self.assertAlmostEqual(r["cpu_pct_of_machine"], 0.1, places=4)

    def test_gone_process_is_skipped(self):
        t = [0.0]
        def sleep(s):
            t[0] += s
        r = lt.sample_waiters(lambda: [1], 10, 5, sampler=lambda p: None,
                              clock=lambda: t[0], sleep=sleep)
        self.assertEqual(r["waiters"], 0)


class Rows(unittest.TestCase):
    def test_read_new_rows_and_rotation(self):
        with tempfile.TemporaryDirectory() as d:
            log = Path(d) / "log.jsonl"
            log.write_text('{"a":1}\n', encoding="utf-8")
            rows, off = lt.read_new_rows(log, 0)
            self.assertEqual(rows, [{"a": 1}])
            log.write_text('{"b":2}\nnot json\n', encoding="utf-8")  # smaller: rotated
            rows, off2 = lt.read_new_rows(log, off + 100)
            self.assertEqual(rows, [{"b": 2}])
            self.assertEqual(lt.read_new_rows(Path(d) / "none", 5), ([], 5))

    def test_metric_rows_filters_by_worktree(self):
        with tempfile.TemporaryDirectory() as d:
            rows = [{"token": True, "queue_depth_at_admission": 0, "worktree": d},
                    {"token": True, "worktree": d},
                    {"token": True, "queue_depth_at_admission": 0, "worktree": d + "x"}]
            self.assertEqual(lt.metric_rows(rows, d), [rows[0]])


def mrow(run, cpu, held=1, cache="hit"):
    return {"run_s": run, "cpu_s": cpu, "held_n": held, "cache": cache,
            "queue_depth_at_admission": 0, "peak_mem_mb": 100, "affinity_hit": True}


class Compare(unittest.TestCase):
    def test_summary_medians(self):
        s = lt.summarize_phase([mrow(10, 4), mrow(12, 5), mrow(11, 6)])
        self.assertEqual((s["jobs"], s["run_s_median"], s["cpu_s_median"]), (3, 11, 5))

    def test_pass_within_five_percent(self):
        base = lt.summarize_phase([mrow(10, 4)] * 6)
        loaded = lt.summarize_phase([mrow(10.4, 4.1)] * 6)
        self.assertTrue(lt.compare(base, loaded)["pass"])

    def test_fail_over_five_percent(self):
        base = lt.summarize_phase([mrow(10, 4)] * 6)
        loaded = lt.summarize_phase([mrow(11, 4)] * 6)
        self.assertFalse(lt.compare(base, loaded)["pass"])

    def test_not_comparable_when_held_n_differs_or_too_few_jobs(self):
        base = lt.summarize_phase([mrow(10, 4)] * 6)
        self.assertFalse(lt.compare(base, lt.summarize_phase([mrow(10, 4, held=2)] * 6))["pass"])
        self.assertFalse(lt.compare(base, lt.summarize_phase([mrow(10, 4)] * 2))["pass"])


class Phase(unittest.TestCase):
    def test_run_phase_with_fakes(self):
        with tempfile.TemporaryDirectory() as d:
            calls = []

            def runner(state, wt, job, timeout):
                calls.append((wt, job))
                return mrow(10, 4)

            t = [0.0]
            orig = lt.sample_waiters

            def fast_sample(pids_fn, dur, interval, sampler=None, **kw):
                return orig(pids_fn, dur, interval, sampler=lambda p: (0.0, 1048576),
                            clock=lambda: t.__setitem__(0, t[0] + dur) or t[0], sleep=lambda s: None)

            lt.sample_waiters = fast_sample
            try:
                ph = lt.run_phase(Path(d), 0, ["w1", "w2"], ["job"], 1, 1, runner=runner)
            finally:
                lt.sample_waiters = orig
            self.assertEqual(len(calls), 2)
            self.assertEqual(ph["summary"]["jobs"], 2)
            self.assertIsNone(ph["sample"])

    def test_parse_args_defaults(self):
        a = lt.parse_args(["--state-dir", "s", "--worktrees", "a,b", "--job", "x"])
        self.assertEqual((a.waiters, a.sample_s), ("0,60", 120.0))


if __name__ == "__main__":
    unittest.main()
