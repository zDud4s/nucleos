#!/usr/bin/env python3
"""scripts/heavy_disk.py disk busy/queue accounting and the incremental heavy_watch history.

Hermetic and fast: /proc/diskstats is simulated text, the clock and sleep are injected (no real
wait), files live in a TemporaryDirectory. Never touches the real nucleos.db or the real disk.
"""

import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import heavy_disk  # noqa: E402

ENV = ("NUCLEOS_HEAVY_DISK_QUEUE_MAX", "NUCLEOS_HEAVY_FAKE_PROBE", "NUCLEOS_HEAVY_DISK_CACHE_S",
       "NUCLEOS_HEAVY_DISK_WINDOW_S")


def stats(**disks):
    """/proc/diskstats text; each disk is (io_ticks_ms, weighted_ms)."""
    return "\n".join(
        f"   8  0 {name} 1 0 1 0 1 0 1 0 0 {t} {w} 0 0 0 0"
        for name, (t, w) in disks.items())


def fake_clock(step_s):
    """A clock advancing `step_s` per call: the sampled window is exactly step_s."""
    t = {"v": 0.0}

    def clock():
        t["v"] += step_s
        return t["v"] - step_s  # first call 0.0, second call step_s
    return clock


def sample_of(before, after, window=1.0):
    reads = iter([before, after])
    return heavy_disk.linux_sample(window, read=lambda: next(reads), sleep=lambda s: None,
                                   clock=fake_clock(window), whole=None)


class QueueLimit(unittest.TestCase):
    def setUp(self):
        self.patch = mock.patch.dict(os.environ, {}, clear=False)
        self.patch.start()
        for k in ENV:
            os.environ.pop(k, None)

    def tearDown(self):
        self.patch.stop()

    def test_scales_with_host(self):
        self.assertEqual(heavy_disk.queue_limit(4), 8.0)      # floor
        self.assertEqual(heavy_disk.queue_limit(32), 16.0)
        self.assertEqual(heavy_disk.queue_limit(128), 64.0)

    def test_env_override_and_off(self):
        os.environ["NUCLEOS_HEAVY_DISK_QUEUE_MAX"] = "5"
        self.assertEqual(heavy_disk.queue_limit(32), 5.0)
        os.environ["NUCLEOS_HEAVY_DISK_QUEUE_MAX"] = "0"
        self.assertEqual(heavy_disk.queue_limit(32), 0.0)
        os.environ["NUCLEOS_HEAVY_DISK_QUEUE_MAX"] = "junk"
        self.assertEqual(heavy_disk.queue_limit(32), 16.0)


class LinuxSample(unittest.TestCase):
    def test_saturated_disk(self):
        # 1 s window: 1000 ms of io ticks (100% busy), 48000 weighted ms (queue 48).
        s = sample_of(stats(sda=(0, 0)), stats(sda=(1000, 48000)))
        self.assertEqual(s["busy_pct"], 100.0)
        self.assertEqual(s["queue"], 48.0)
        self.assertEqual(s["disks"], ["sda"])

    def test_idle_disk_and_worst_wins(self):
        s = sample_of(stats(sda=(0, 0), sdb=(0, 0)), stats(sda=(10, 10), sdb=(500, 1500)))
        self.assertEqual(s["busy_pct"], 50.0)
        self.assertEqual(s["queue"], 1.5)

    def test_skips_loop_and_counter_reset(self):
        s = sample_of(stats(loop0=(0, 0), sda=(900, 900)), stats(loop0=(1000, 9000), sda=(5, 5)))
        self.assertIsNone(s)  # loop skipped, sda counter went backwards: no usable delta

    def test_no_counter_fails_open(self):
        def boom():
            raise OSError("no /proc/diskstats")
        self.assertIsNone(heavy_disk.linux_sample(0.0, read=boom, sleep=lambda s: None))
        self.assertIsNone(sample_of("garbage\n", "garbage\n"))


class Admission(unittest.TestCase):
    def setUp(self):
        self.patch = mock.patch.dict(os.environ, {}, clear=False)
        self.patch.start()
        for k in ENV:
            os.environ.pop(k, None)

    def tearDown(self):
        self.patch.stop()

    def test_deep_queue_refuses_even_when_busy_looks_low(self):
        out = heavy_disk.apply_queue_rule({"busy_pct": 40.0, "queue": 48.0}, 90.0, limit=16.0)
        self.assertGreaterEqual(out["busy_pct"], 90.0)
        self.assertTrue(out["queue_saturated"])

    def test_shallow_queue_unchanged(self):
        s = {"busy_pct": 40.0, "queue": 2.0}
        self.assertIs(heavy_disk.apply_queue_rule(s, 90.0, limit=16.0), s)

    def test_gate_off_limit_off_and_missing_queue_do_not_gate(self):
        deep = {"busy_pct": 40.0, "queue": 99.0}
        self.assertIs(heavy_disk.apply_queue_rule(deep, 0.0, limit=16.0), deep)
        self.assertIs(heavy_disk.apply_queue_rule(deep, 90.0, limit=0.0), deep)
        noq = {"busy_pct": 40.0}
        self.assertIs(heavy_disk.apply_queue_rule(noq, 90.0, limit=16.0), noq)
        self.assertIsNone(heavy_disk.apply_queue_rule(None, 90.0, limit=16.0))

    def test_no_counter_fails_open(self):
        with tempfile.TemporaryDirectory() as d, \
                mock.patch.object(heavy_disk, "linux_sample", return_value=None):
            self.assertIsNone(heavy_disk.admission_sample(None, d, 90.0))

    def test_linux_sample_is_cached_and_gates(self):
        if not sys.platform.startswith("linux"):
            self.skipTest("the /proc/diskstats path is Linux only")
        sat = {"busy_pct": 100.0, "queue": 48.0, "disks": ["sda"], "ts": 1000.0}
        with tempfile.TemporaryDirectory() as d, \
                mock.patch.object(heavy_disk, "linux_sample", return_value=sat) as m:
            out = heavy_disk.admission_sample(None, d, 90.0, now=1000.0)
            self.assertGreaterEqual(out["busy_pct"], 90.0)
            self.assertEqual(json.loads((Path(d) / "disk.json").read_text())["queue"], 48.0)
            heavy_disk.admission_sample(None, d, 90.0, now=1001.0)  # within the cache TTL
            self.assertEqual(m.call_count, 1)

    def test_probe_result_is_used_and_not_resampled(self):
        probe = {"busy_pct": 97.0, "queue": 1.0}
        with mock.patch.object(heavy_disk, "linux_sample") as m:
            out = heavy_disk.admission_sample(probe, None, 90.0)
        self.assertEqual(out["busy_pct"], 97.0)
        m.assert_not_called()


class WatchHistory(unittest.TestCase):
    """heavy_watch.history() reads only the appended bytes of log.jsonl."""

    def test_incremental(self):
        import heavy_watch as W
        with tempfile.TemporaryDirectory() as d:
            log = Path(d) / "log.jsonl"
            log.write_text('{"a": 1}\n{"a": 2}\n', encoding="utf-8")
            with mock.patch.object(W.heavy, "state_dir", return_value=Path(d)):
                W._history_cache.update({"size": -1, "rows": []})
                self.assertEqual([r["a"] for r in W.history()], [1, 2])
                with open(log, "a", encoding="utf-8") as f:
                    f.write('{"a": 3}\n{"a": 4')  # last line half-written
                self.assertEqual([r["a"] for r in W.history()], [1, 2, 3])
                with open(log, "a", encoding="utf-8") as f:
                    f.write("}\n")
                self.assertEqual([r["a"] for r in W.history()], [1, 2, 3, 4])
                log.write_text('{"a": 9}\n', encoding="utf-8")  # shrank: start over
                self.assertEqual([r["a"] for r in W.history()], [9])
                W._history_cache.update({"size": -1, "rows": []})


if __name__ == "__main__":
    unittest.main()
