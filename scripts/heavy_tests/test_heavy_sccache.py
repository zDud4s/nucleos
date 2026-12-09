#!/usr/bin/env python3
"""Tests for the broker's sccache handling: one server and one cache for every job (env pinning,
caller override respected) and the hit/miss/non-cacheable delta recorded per job, best effort.

    python -m pytest -q scripts/heavy_tests/test_heavy_sccache.py
"""

from __future__ import annotations

import importlib.util
import json
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("heavy_sccache", ROOT / "scripts" / "heavy.py")
heavy = importlib.util.module_from_spec(spec)
spec.loader.exec_module(heavy)

STATS = json.dumps({"stats": {
    "cache_hits": {"counts": {"Rust": 3, "C/C++": 1}},
    "cache_misses": {"counts": {"Rust": 5}},
    "requests_not_cacheable": 41}})


class PinEnv(unittest.TestCase):
    def test_defaults_pinned(self):
        with mock.patch.dict("os.environ", {"NUCLEOS_DEV_HOME": "C:/dev"}):
            env = heavy.pin_sccache_env({})
        self.assertEqual(env["SCCACHE_SERVER_PORT"], "4226")
        self.assertEqual(env["SCCACHE_CACHE_SIZE"], "10G")
        self.assertEqual(Path(env["SCCACHE_DIR"]), Path("C:/dev") / "sccache")

    def test_override_respected(self):
        env = heavy.pin_sccache_env({"SCCACHE_DIR": "x", "SCCACHE_CACHE_SIZE": "2G",
                                     "SCCACHE_SERVER_PORT": "5000"})
        self.assertEqual((env["SCCACHE_DIR"], env["SCCACHE_CACHE_SIZE"],
                          env["SCCACHE_SERVER_PORT"]), ("x", "2G", "5000"))

    def test_incremental_off_by_default(self):
        # sccache refuses incremental compiles: workspace members were never cached.
        self.assertEqual(heavy.pin_sccache_env({})["CARGO_INCREMENTAL"], "0")

    def test_incremental_value_is_worktree_independent(self):
        a = heavy.pin_sccache_env({"PWD": "C:/wt/a"})["CARGO_INCREMENTAL"]
        b = heavy.pin_sccache_env({"PWD": "C:/wt/b"})["CARGO_INCREMENTAL"]
        self.assertEqual(a, b)

    def test_incremental_caller_wins(self):
        self.assertEqual(heavy.pin_sccache_env({"CARGO_INCREMENTAL": "1"})["CARGO_INCREMENTAL"],
                         "1")


class Stats(unittest.TestCase):
    def test_parse_and_delta(self):
        a = heavy.parse_sccache_stats(STATS)
        self.assertEqual(a, {"hits": 4, "misses": 5, "noncacheable": 41})
        b = {"hits": 10, "misses": 6, "noncacheable": 45}
        self.assertEqual(heavy.sccache_delta(a, b), {
            "sccache_hits": 6, "sccache_misses": 1, "sccache_noncacheable": 4})

    def test_delta_without_a_side_is_empty(self):
        self.assertEqual(heavy.sccache_delta(None, {"hits": 1, "misses": 1, "noncacheable": 1}), {})

    def test_bad_json_is_none(self):
        self.assertIsNone(heavy.parse_sccache_stats("not json"))

    def test_failures_never_raise(self):
        env = {"PATH": ""}
        with mock.patch.object(heavy, "_sccache_exe", return_value="sccache"):
            with mock.patch.object(heavy.subprocess, "run", side_effect=OSError("boom")):
                self.assertIsNone(heavy.sccache_counters(env))
            with mock.patch.object(heavy.subprocess, "run",
                                   side_effect=heavy.subprocess.TimeoutExpired("sccache", 5)):
                self.assertIsNone(heavy.sccache_counters(env))
        with mock.patch.object(heavy, "_sccache_exe", return_value=None):
            self.assertIsNone(heavy.sccache_counters(env))


if __name__ == "__main__":
    unittest.main()
