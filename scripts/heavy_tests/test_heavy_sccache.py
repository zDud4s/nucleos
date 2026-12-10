#!/usr/bin/env python3
"""Tests for the broker's sccache handling: one server and one cache for every job (env pinning,
caller override respected), the server started outside the job's kill-on-close job, and the
hit/miss/non-cacheable delta recorded per job, best effort.

    python -m pytest -q scripts/heavy_tests/test_heavy_sccache.py
"""

from __future__ import annotations

import importlib.util
import json
import os
import tempfile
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

    def test_server_never_idles_out_unless_the_caller_says(self):
        self.assertEqual(heavy.pin_sccache_env({})["SCCACHE_IDLE_TIMEOUT"], "0")
        self.assertEqual(heavy.pin_sccache_env({"SCCACHE_IDLE_TIMEOUT": "60"})
                         ["SCCACHE_IDLE_TIMEOUT"], "60")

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


class StartServer(unittest.TestCase):
    NO_WINDOW = 0x08000000
    BREAKAWAY = 0x01000000

    def start(self, env: dict, exe: str | None = "sccache", **run_kw):
        with mock.patch.object(heavy, "_sccache_exe", return_value=exe):
            with mock.patch.object(heavy.subprocess, "run", **run_kw) as run:
                self.assertIsNone(heavy.ensure_sccache_server(env))
        return run

    def test_starts_detached_from_the_pipes(self):
        run = self.start({"RUSTC_WRAPPER": "sccache"})
        run.assert_called_once()
        self.assertEqual(run.call_args.args[0], ["sccache", "--start-server"])
        kw = run.call_args.kwargs
        for stream in ("stdin", "stdout", "stderr"):
            self.assertEqual(kw[stream], heavy.subprocess.DEVNULL)
        self.assertGreater(kw["timeout"], 0)

    @unittest.skipUnless(os.name == "nt", "creationflags are only set on Windows")
    def test_breaks_away_from_an_outer_job(self):
        flags = self.start({"RUSTC_WRAPPER": "sccache"}).call_args.kwargs["creationflags"]
        self.assertEqual(flags, self.NO_WINDOW | self.BREAKAWAY)

    @unittest.skipUnless(os.name == "nt", "creationflags are only set on Windows")
    def test_falls_back_when_breakaway_is_refused(self):
        run = self.start({"RUSTC_WRAPPER": "sccache"},
                         side_effect=[PermissionError("denied"), mock.Mock(returncode=0)])
        self.assertEqual([c.kwargs["creationflags"] for c in run.call_args_list],
                         [self.NO_WINDOW | self.BREAKAWAY, self.NO_WINDOW])

    def test_wrapper_from_the_cargo_config(self):
        with tempfile.TemporaryDirectory() as home:
            Path(home, "config.toml").write_text('[build]\nrustc-wrapper = "sccache"\n',
                                                 encoding="utf-8")
            self.start({"CARGO_HOME": home}).assert_called_once()

    def test_noop_without_sccache(self):
        self.start({"RUSTC_WRAPPER": "sccache"}, exe=None).assert_not_called()

    def test_noop_when_sccache_is_not_the_wrapper(self):
        self.start({"RUSTC_WRAPPER": ""}).assert_not_called()
        self.start({"CARGO_BUILD_RUSTC_WRAPPER": "other-wrapper"}).assert_not_called()
        with tempfile.TemporaryDirectory() as home:
            self.start({"CARGO_HOME": home}).assert_not_called()

    def test_isolated_broker_and_opt_out_start_nothing(self):
        env = {"RUSTC_WRAPPER": "sccache"}
        self.start(dict(env, NUCLEOS_HEAVY_DIR="x")).assert_not_called()
        self.start(dict(env, NUCLEOS_HEAVY_SCCACHE_START="0")).assert_not_called()
        self.start(dict(env, NUCLEOS_HEAVY_DIR="x",
                        NUCLEOS_HEAVY_SCCACHE_START="1")).assert_called()

    def test_already_running_or_failing_never_raises(self):
        env = {"RUSTC_WRAPPER": "sccache"}
        self.start(env, return_value=mock.Mock(returncode=2))
        self.start(env, side_effect=OSError("boom"))
        self.start(env, side_effect=heavy.subprocess.TimeoutExpired("sccache", 15))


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


class StartServer(unittest.TestCase):
    """The spawn is always mocked: no test starts a real server."""

    def start(self, exe="sccache", switch="1", **run_kw):
        env = {"SCCACHE_SERVER_PORT": "4226"}
        with mock.patch.dict("os.environ", {"NUCLEOS_HEAVY_SCCACHE_START": switch}), \
                mock.patch.object(heavy, "_sccache_exe", return_value=exe), \
                mock.patch.object(heavy.subprocess, "run", **run_kw) as run:
            heavy.ensure_sccache_server(env)
        return env, run

    def test_starts_with_the_pinned_env_and_no_pipes(self):
        env, run = self.start()
        run.assert_called_once()
        self.assertEqual(run.call_args.args[0], ["sccache", "--start-server"])
        kw = run.call_args.kwargs
        self.assertIs(kw["env"], env)
        for stream in ("stdin", "stdout", "stderr"):
            self.assertEqual(kw[stream], heavy.subprocess.DEVNULL)
        self.assertLessEqual(kw["timeout"], 10)

    @unittest.skipUnless(heavy.os.name == "nt", "Job objects are Windows only")
    def test_breaks_away_and_falls_back_when_refused(self):
        _, run = self.start(side_effect=[PermissionError("no breakaway"), mock.DEFAULT])
        first, second = (c.kwargs["creationflags"] for c in run.call_args_list)
        self.assertTrue(first & 0x01000000)
        self.assertFalse(second & 0x01000000)

    def test_failures_never_raise(self):
        self.start(side_effect=OSError("boom"))
        self.start(side_effect=heavy.subprocess.TimeoutExpired("sccache", 10))

    def test_no_sccache_or_switched_off_spawns_nothing(self):
        self.start(exe=None)[1].assert_not_called()
        self.start(switch="0")[1].assert_not_called()


if __name__ == "__main__":
    unittest.main()
