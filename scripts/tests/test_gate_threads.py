#!/usr/bin/env python3
"""scripts/gate_threads.py: cpus, suite cap and measured history -> nextest --test-threads."""

import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from gate_threads import history, read_rows, row_sample, row_threads, setting, size, threads  # noqa: E402

CLS = "cargo|nextest|nucleos-core+nucleos-daemon|a|c"


def row(**over):
    """A no-build full run: 10 threads, 1000 s of tests, 2000 CPU-s = 0.2 cores per slot."""
    base = {"cls": CLS, "argv": ["cargo", "nextest", "run", "--test-threads", "10"], "exit": 0,
            "build_s": 3.0, "test_s": 1000.0, "cpu_s": 2000.0, "peak_mem_mb": 500.0,
            "tests_total": 100, "tests_done": 100}
    base.update(over)
    return base


class GateThreads(unittest.TestCase):
    def test_share_of_cpus(self):
        self.assertEqual(threads(24, 3, {}), 8)
        self.assertEqual(threads(16, 4, {}), 4)

    def test_floor_is_two(self):
        self.assertEqual(threads(4, 3, {}), 2)
        self.assertEqual(threads(1, 3, {}), 2)
        self.assertEqual(threads(None, 3, {}), 2)

    def test_cap_off_or_junk_means_all_cpus(self):
        self.assertEqual(threads(12, 0, {}), 12)
        self.assertEqual(threads(12, None, {}), 12)

    def test_env_wins(self):
        self.assertEqual(threads(24, 3, {"NUCLEOS_GATE_TEST_THREADS": "5"}), 5)
        self.assertEqual(threads(24, 3, {"NEXTEST_TEST_THREADS": "1"}), 1)
        both = {"NUCLEOS_GATE_TEST_THREADS": "6", "NEXTEST_TEST_THREADS": "1"}
        self.assertEqual(threads(24, 3, both), 6)
        self.assertEqual(threads(24, 3, {"NUCLEOS_GATE_TEST_THREADS": "x"}), 8)

    def test_brokers_own_share_is_not_an_override(self):
        env = {"NEXTEST_TEST_THREADS": "10", "NUCLEOS_HEAVY_CPU_SHARE": "10"}
        self.assertEqual(threads(24, 3, env), 8)
        env["NEXTEST_TEST_THREADS"] = "4"
        self.assertEqual(threads(24, 3, env), 4)


class MeasuredSizing(unittest.TestCase):
    def test_threads_from_cores_per_slot(self):
        self.assertEqual(size(24, 3, [(0.5, None)] * 3, 3), (16, 0.5, 3))
        self.assertEqual(size(24, 3, [(2.0, None)] * 3, 3)[0], 4)
        self.assertEqual(size(4, 3, [(2.0, None)] * 3, 3)[0], 2)

    def test_median_ignores_an_outlier(self):
        self.assertEqual(size(24, 3, [(0.5, None), (0.5, None), (9.0, None)], 3)[0], 16)

    def test_ceiling(self):
        samples = [(0.2, None)] * 3
        self.assertEqual(size(32, 3, samples, 3)[0], 32)
        self.assertEqual(size(32, 3, samples, 3, ceiling=20)[0], 20)

    def test_too_little_history_is_the_cpu_share(self):
        self.assertEqual(size(24, 3, [(0.2, None)] * 2, 3), (8, None, 2))
        self.assertEqual(size(24, 3), (8, None, 0))

    def test_memory_guard(self):
        samples = [(0.2, 50.0), (0.2, 100.0), (0.2, None)]
        # (8000 - 2000) / (3 suites * 100 MB per thread) = 20
        self.assertEqual(size(32, 3, samples, 3, total_mb=8000, floor_mb=2000)[0], 20)
        self.assertEqual(size(32, 3, samples, 3, total_mb=64000, floor_mb=6000)[0], 32)
        self.assertEqual(size(32, 3, samples, 3, total_mb=2000, floor_mb=2000)[0], 2)


class LogRows(unittest.TestCase):
    def test_sample(self):
        self.assertEqual(row_sample(row(), 32, 10), (0.2, 50.0))

    def test_unusable_rows(self):
        for bad in (row(build_s=600.0), row(build_s=None), row(cpu_s=None), row(test_s=0),
                    row(exit=101), row(tests_done=40), row(tests_total=None), row(suspended_s=5),
                    row(cls="cargo|nextest|nucleos-core|a|n"), row(cls="cargo|test|-|a|n"),
                    row(cls="cargo|nextest|ws|f|n"), row(argv=None),
                    row(argv=["cargo", "nextest", "run", "-E", "test(x)"]), {}):
            self.assertIsNone(row_sample(bad, 32, 10), bad)

    def test_thread_count_of_a_row(self):
        plain = ["cargo", "nextest", "run"]
        self.assertEqual(row_threads(row(cpu_share=32), 16), 10)
        self.assertEqual(row_threads(row(argv=plain + ["--test-threads=7"]), 16), 7)
        self.assertEqual(row_threads(row(argv=plain, cpu_share=8), 16), 8)
        self.assertEqual(row_threads(row(argv=plain), 16), 16)
        self.assertIsNone(row_threads(row(argv=plain + ["--test-threads", "num-cpus"]), 16))

    def test_window_keeps_the_newest(self):
        rows = [row(cpu_s=1000.0), row(), row(build_s=600.0)]
        self.assertEqual(history(rows, 32, 10, 1), [(0.2, 50.0)])

    def test_tail_of_both_logs_oldest_first(self):
        with tempfile.TemporaryDirectory() as d:
            Path(d, "log.jsonl.1").write_bytes(json.dumps({"n": 1}).encode() + b"\n")
            Path(d, "log.jsonl").write_bytes(b'{"n": 9}\njunk\n[1]\n{"n": 2}\n')
            self.assertEqual(read_rows(d, 1000), [{"n": 1}, {"n": 9}, {"n": 2}])
            self.assertEqual(read_rows(d, 15), [{"n": 1}, {"n": 2}])  # n=9 is before the tail
            self.assertEqual(read_rows(Path(d, "absent"), 1000), [])

    def test_settings(self):
        self.assertEqual(setting("window", {}, {}), 20)
        self.assertEqual(setting("window", {}, {"gate_threads_window": 5}), 5)
        env = {"NUCLEOS_GATE_THREADS_WINDOW": "7"}
        self.assertEqual(setting("window", env, {"gate_threads_window": 5}), 7)


if __name__ == "__main__":
    unittest.main()
