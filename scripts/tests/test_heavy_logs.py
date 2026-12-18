#!/usr/bin/env python3
"""scripts/heavy_logs.py: metric-line schema, size rotation without lost lines, slow sampling."""

import json
import os
import sys
import tempfile
import threading
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(SCRIPTS))

import heavy_logs as hl  # noqa: E402


def full_row(**over):
    row = {"queue_depth_at_admission": 3, "held_n": 1, "cache": "hit", "slot": 2,
           "affinity_hit": True, "wait_token_s": 0.5, "run_s": 10.0, "cpu_s": 4.0,
           "peak_mem_mb": 512}
    row.update(over)
    return row


class MetricSchema(unittest.TestCase):
    def test_complete_row_is_valid(self):
        self.assertEqual(hl.validate_metric(full_row()), [])

    def test_missing_fields_reported(self):
        bad = hl.validate_metric({})
        for k in hl.METRIC_FIELDS:
            self.assertIn(f"missing {k}", bad)

    def test_bad_values_reported(self):
        self.assertTrue(hl.validate_metric(full_row(cache="weird")))
        self.assertTrue(hl.validate_metric(full_row(run_s=-1)))
        self.assertTrue(hl.validate_metric(full_row(slot="a")))
        self.assertTrue(hl.validate_metric(full_row(affinity_hit="yes")))

    def test_complete_metric_fills_from_context(self):
        row = {"wait_token_s": 1.0, "run_s": 2.0}
        hl.complete_metric(row, {"queue_depth": 5, "held_n": 2, "slot": 1, "affinity_hit": False})
        self.assertEqual(hl.validate_metric(row), [])
        self.assertEqual((row["queue_depth_at_admission"], row["held_n"], row["slot"]), (5, 2, 1))
        self.assertEqual(row["cache"], "miss_src")

    def test_complete_metric_keeps_existing_cache_and_values(self):
        row = {"cache": "miss_env", "slot": 3, "wait_token_s": 0, "run_s": 0}
        hl.complete_metric(row, {"queue_depth": 0, "held_n": 0, "slot": 9, "affinity_hit": None})
        self.assertEqual((row["cache"], row["slot"]), ("miss_env", 3))

    def test_derive_cache(self):
        self.assertEqual(hl.derive_cache({"fp_hit": True, "compiled": 0}, None), "hit")
        self.assertEqual(hl.derive_cache({}, False), "miss_src")
        self.assertEqual(hl.derive_cache({}, None), "miss_none")


class Rotation(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.path = Path(self.tmp.name) / "log.jsonl"

    def tearDown(self):
        self.tmp.cleanup()

    def test_under_cap_does_not_rotate(self):
        hl.append_rotating(self.path, b"x\n", cap=100)
        self.assertFalse(Path(str(self.path) + ".1").exists())

    def test_over_cap_renames_to_dot1(self):
        self.path.write_bytes(b"a" * 50)
        hl.append_rotating(self.path, b"new\n", cap=40)
        self.assertEqual(Path(str(self.path) + ".1").read_bytes(), b"a" * 50)
        self.assertEqual(self.path.read_bytes(), b"new\n")

    def test_keeps_only_three_generations(self):
        for i in range(6):
            self.path.write_bytes(f"gen{i}".encode() * 20)
            hl.append_rotating(self.path, b"n\n", cap=10)
        names = sorted(p.name for p in self.path.parent.iterdir())
        self.assertEqual(names, ["log.jsonl", "log.jsonl.1", "log.jsonl.2", "log.jsonl.3"])
        self.assertTrue(Path(str(self.path) + ".1").read_bytes().startswith(b"gen5"))

    def test_max_bytes_env(self):
        old = os.environ.get("NUCLEOS_HEAVY_LOG_MAX_BYTES")
        try:
            os.environ["NUCLEOS_HEAVY_LOG_MAX_BYTES"] = "123"
            self.assertEqual(hl.max_bytes(), 123)
            os.environ["NUCLEOS_HEAVY_LOG_MAX_BYTES"] = "banana"
            self.assertEqual(hl.max_bytes(), hl.DEFAULT_MAX_BYTES)
        finally:
            if old is None:
                os.environ.pop("NUCLEOS_HEAVY_LOG_MAX_BYTES", None)
            else:
                os.environ["NUCLEOS_HEAVY_LOG_MAX_BYTES"] = old

    def test_concurrent_writers_lose_no_line(self):
        threads_n, per = 8, 150
        line = lambda t, i: (json.dumps({"t": t, "i": i, "pad": "p" * 40}) + "\n").encode()
        # Cap small enough to rotate many times, keep large enough to retain every generation.
        keep = 200

        def work(t):
            for i in range(per):
                hl.append_rotating(self.path, line(t, i), cap=2000, keep=keep)

        ts = [threading.Thread(target=work, args=(t,)) for t in range(threads_n)]
        for t in ts:
            t.start()
        for t in ts:
            t.join()
        seen = set()
        for p in self.path.parent.iterdir():
            if p.name.startswith("log.jsonl") and not p.name.endswith(".rot"):
                for ln in p.read_text().splitlines():
                    r = json.loads(ln)  # a torn line would raise here
                    seen.add((r["t"], r["i"]))
        self.assertEqual(len(seen), threads_n * per)


class Sampling(unittest.TestCase):
    def test_one_in_n_per_reason(self):
        s = hl.SlowSampler(4)
        held = [s.keep("held") for _ in range(8)]
        self.assertEqual(held, [True, False, False, False, True, False, False, False])
        self.assertTrue(s.keep("waited"))  # its own counter, first one kept

    def test_n_one_keeps_all(self):
        s = hl.SlowSampler(1)
        self.assertTrue(all(s.keep("held") for _ in range(5)))


if __name__ == "__main__":
    unittest.main()
