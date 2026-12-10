#!/usr/bin/env python3
"""Tests for the broker's auto capacity limits (spec 2026-11-28-limites-auto-capacidade-design,
broker side): the pure decision functions (driven by the shared vectors
core/tests/vectors/capacity_auto.json, also read by the Rust daemon), the modes, headroom.json,
`heavy.py probe`, the status lines, and fail-safe to the fixed values. Hermetic: state lives in a
temp NUCLEOS_HEAVY_DIR and the machine is NUCLEOS_HEAVY_FAKE_PROBE / NUCLEOS_HEAVY_FAKE_DISK.

    python -m pytest -q scripts/heavy_tests/test_heavy_auto.py
"""

from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import math
import os
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]


def _load(name, rel):
    spec = importlib.util.spec_from_file_location(name, ROOT / rel)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


hc = _load("heavy_cost_auto", "scripts/heavy_cost.py")
heavy = _load("heavy_auto", "scripts/heavy.py")
VECTORS = ROOT / "core" / "tests" / "vectors" / "capacity_auto.json"

IDLE = {"logical": 32, "total_mb": 65536, "avail_mb": 40000, "busy_cores": 2.0}
LOADED = {"logical": 32, "total_mb": 65536, "avail_mb": 1000, "busy_cores": 30.0}
FIXED = {"suite_cap": 3, "max_jobs": 4, "target_slots": 4}
MODE_ENVS = ("SUITE_CAP", "MAX_JOBS", "TARGET_SLOTS", "CAP_MAX")


class Vectors(unittest.TestCase):
    def test_file_is_documented(self):
        data = json.loads(VECTORS.read_text(encoding="utf-8"))
        self.assertIn("format", data)
        self.assertGreaterEqual(len(data["cases"]), 5)

    def test_every_case(self):
        data = json.loads(VECTORS.read_text(encoding="utf-8"))
        for case in data["cases"]:
            with self.subTest(case["name"]):
                self.assertEqual(len(case["steps"]), len(case["expect"]))
                st, got = None, []
                for t, f in case["steps"]:
                    st = hc.auto_step(st, case["params"], t, f)
                    got.append(st["value"])
                self.assertEqual(got, case["expect"])

    def test_vectors_cover_the_contract(self):
        data = json.loads(VECTORS.read_text(encoding="utf-8"))
        names = " ".join(c["name"] for c in data["cases"])
        for word in ("slow_rise", "fast_fall", "no_oscillation", "floor_at_fixed", "ceiling_at_H"):
            self.assertIn(word, names)


class Formulas(unittest.TestCase):
    def test_h_is_monotonic_and_at_least_one(self):
        for fn in (hc.auto_h_suite_cap, hc.auto_h_max_jobs):
            for lg in (1, 4, 8, 16, 32, 64):
                prev = 1
                for gb in range(1, 130):
                    v = fn(lg, gb * 1024)
                    self.assertGreaterEqual(v, prev)
                    prev = v
                for mb in (4096, 16384, 65536):
                    prev = 1
                    for cores in range(1, 65):
                        v = fn(cores, mb)
                        self.assertGreaterEqual(v, prev)
                        prev = v

    def test_h_values(self):
        self.assertEqual(hc.auto_h_suite_cap(32, 65536), 8)
        self.assertEqual(hc.auto_h_suite_cap(8, 65536), 2)
        self.assertEqual(hc.auto_h_suite_cap(2, 4096), 1)
        self.assertEqual(hc.auto_h_max_jobs(32, 65536), 11)
        self.assertEqual(hc.auto_h_max_jobs(4, 65536), 4)
        self.assertEqual(hc.auto_h_max_jobs(1, 100), 1)

    def test_slack_is_the_minimum(self):
        self.assertAlmostEqual(hc.auto_slack(IDLE), 30 / 32)
        self.assertAlmostEqual(hc.auto_slack(dict(IDLE, avail_mb=8192)), 0.25)
        self.assertAlmostEqual(hc.auto_slack(IDLE, {"busy_pct": 60, "queue": 0.5}), 0.4)

    def test_disk_queue_above_threshold_forces_zero(self):
        self.assertEqual(hc.auto_slack(IDLE, {"busy_pct": 1, "queue": 9}), 0.0)
        self.assertGreater(hc.auto_slack(IDLE, {"busy_pct": 1, "queue": 4}), 0.5)

    def test_suite_slack_counts_writes(self):
        f = hc.auto_slack(IDLE)
        self.assertEqual(hc.auto_suite_slack(f, {"write_mb": 0}), f)
        self.assertAlmostEqual(hc.auto_suite_slack(f, {"write_mb": 400}), 0.2)
        self.assertEqual(hc.auto_suite_slack(f, {"write_mb": 900}), 0.0)
        self.assertEqual(hc.auto_suite_slack(f, None), f)

    def test_unreadable_probe_has_no_slack(self):
        self.assertIsNone(hc.auto_slack(None))
        self.assertIsNone(hc.auto_slack({"logical": 4, "total_mb": 100, "avail_mb": None,
                                         "busy_cores": 0}))

    def test_rounding_half_up(self):
        self.assertEqual([hc.auto_rnd(x) for x in (0.5, 1.5, 2.5, 2.49)], [1, 2, 3, 2])

    def test_nonfinite_f_gives_fixed(self):
        p = {"fixed": 3, "H": 7}
        st = None
        for i in range(8):
            st = hc.auto_step(st, p, i * 30.0, 1.0)
        self.assertGreater(st["value"], 3)
        for bad in (None, math.nan, math.inf):
            self.assertEqual(hc.auto_step(st, p, 400.0, bad)["value"], 3)


class Base(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.dir = Path(self.tmp.name)
        patcher = mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_DIR": str(self.dir),
                                               "NUCLEOS_HEAVY_LOCAL": "1"})
        patcher.start()
        self.addCleanup(patcher.stop)
        for n in MODE_ENVS:
            os.environ.pop(f"NUCLEOS_HEAVY_{n}_MODE", None)
        for k in ("NUCLEOS_HEAVY_SUITE_CAP", "NUCLEOS_HEAVY_CAP_MAX",
                  "NUCLEOS_HEAVY_TARGET_SLOTS", "NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS",
                  "NUCLEOS_HEAVY_FAKE_PROBE", "NUCLEOS_HEAVY_FAKE_DISK"):
            os.environ.pop(k, None)

    def config(self, **kv):
        (self.dir / "config.json").write_text(json.dumps(kv), encoding="utf-8")

    def ticks(self, p, seconds, start=None, step=10.0, disk=None):
        """Run auto_tick every `step` s ending near now; returns (last snapshot, last time)."""
        t = time.time() - seconds if start is None else start
        end = t + seconds
        snap, last = None, t
        while t <= end:
            snap, last = hc.auto_tick(self.dir, p, disk, FIXED, now=t), t
            t += step
        return snap, last


class Modes(Base):
    def test_default_is_fixed_and_unchanged(self):
        for n in ("suite_cap", "max_jobs", "target_slots", "cap_max"):
            self.assertEqual(hc.auto_mode(n), "fixed")
        self.assertEqual(hc.suite_cap(), 3)
        self.assertEqual(heavy.target_slots(), heavy.target_slots_fixed())
        self.assertEqual(heavy.cap_max(), 2)
        self.ticks(IDLE, 200)  # a snapshot exists, but the mode is fixed
        self.assertEqual(hc.suite_cap(), 3)
        self.assertEqual(heavy.target_slots(), heavy.target_slots_fixed())

    def test_env_and_config_modes(self):
        os.environ["NUCLEOS_HEAVY_SUITE_CAP_MODE"] = "auto"
        self.assertEqual(hc.auto_mode("suite_cap"), "auto")
        self.config(suite_cap_mode="fixed")  # config wins over env
        self.assertEqual(hc.auto_mode("suite_cap"), "fixed")
        self.config(max_jobs_mode="auto")
        self.assertEqual(hc.auto_mode("max_jobs"), "auto")
        os.environ["NUCLEOS_HEAVY_TARGET_SLOTS_MODE"] = "bogus"
        self.assertEqual(hc.auto_mode("target_slots"), "fixed")

    def test_suite_cap_rises_when_idle_and_falls_when_loaded(self):
        os.environ["NUCLEOS_HEAVY_SUITE_CAP_MODE"] = "auto"
        snap, t = self.ticks(IDLE, 150)
        self.assertEqual(snap["auto"]["suite_cap"]["H"], 8)
        cap = hc.suite_cap()
        self.assertGreater(cap, 3)
        self.assertLessEqual(cap, 3 + 1 + 150 // 30)  # one step per 30 s interval at most
        self.ticks(LOADED, 100, start=t + 10)
        # the loaded ticks are in the past now; fall is checked on the state they wrote
        st = json.loads((self.dir / "auto.json").read_text())
        self.assertEqual(st["numbers"]["suite_cap"]["value"], 3)

    def test_max_jobs_floor_of_four_is_kept(self):
        os.environ["NUCLEOS_HEAVY_MAX_JOBS_MODE"] = "auto"
        os.environ["NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS"] = "2"
        self.assertGreaterEqual(hc.dynamic_max_jobs(IDLE), 4)
        self.ticks(LOADED, 100)
        self.assertGreaterEqual(hc.dynamic_max_jobs(IDLE), 4)

    def test_target_slots_ceiling_is_h_of_max_jobs(self):
        os.environ["NUCLEOS_HEAVY_TARGET_SLOTS_MODE"] = "auto"
        snap, _ = self.ticks(IDLE, 600, start=time.time() - 600)
        h = hc.auto_h_max_jobs(32, 65536)
        self.assertEqual(snap["auto"]["target_slots"]["H"], h)
        self.assertLessEqual(snap["ceiling_target_slots"], h)
        self.assertGreater(snap["ceiling_target_slots"], 4)

    def test_cap_max_follows_suite_cap_and_never_takes_the_gate_place(self):
        os.environ["NUCLEOS_HEAVY_SUITE_CAP_MODE"] = "auto"
        os.environ["NUCLEOS_HEAVY_CAP_MAX_MODE"] = "auto"
        self.ticks(IDLE, 200)
        cap = hc.suite_cap()
        self.assertGreater(cap, 3)
        self.assertEqual(heavy.cap_max(), cap - 1)
        self.assertLess(heavy.cap_max(), hc.suite_cap())  # a place stays free for the gate
        os.environ["NUCLEOS_HEAVY_CAP_MAX_MODE"] = "fixed"
        self.assertEqual(heavy.cap_max(), 2)


class FailSafe(Base):
    def setUp(self):
        super().setUp()
        for n in ("SUITE_CAP", "MAX_JOBS", "TARGET_SLOTS"):
            os.environ[f"NUCLEOS_HEAVY_{n}_MODE"] = "auto"

    def good(self):
        snap, _ = self.ticks(IDLE, 300)
        self.assertGreater(snap["ceiling_suite_cap"], 3)
        self.assertGreater(hc.suite_cap(), 3)

    def test_absent_snapshot_is_fixed(self):
        self.assertEqual(hc.suite_cap(), 3)
        self.assertEqual(heavy.target_slots(), heavy.target_slots_fixed())

    def test_stale_snapshot_is_fixed(self):
        self.good()
        p = self.dir / "headroom.json"
        d = json.loads(p.read_text())
        d["ts"] -= 3600
        p.write_text(json.dumps(d))
        self.assertEqual(hc.suite_cap(), 3)
        self.assertEqual(heavy.target_slots(), heavy.target_slots_fixed())

    def test_corrupt_snapshot_is_fixed(self):
        self.good()
        p = self.dir / "headroom.json"
        p.write_text("{not json", encoding="utf-8")
        self.assertEqual(hc.suite_cap(), 3)
        p.write_text("[1, 2]", encoding="utf-8")
        self.assertEqual(hc.suite_cap(), 3)
        p.write_text(json.dumps({"ts": "x", "ceiling_suite_cap": 9}), encoding="utf-8")
        self.assertEqual(hc.suite_cap(), 3)

    def test_corrupt_state_file_restarts_from_fixed(self):
        (self.dir / "auto.json").write_text("garbage", encoding="utf-8")
        snap = hc.auto_tick(self.dir, IDLE, None, FIXED, now=1000.0)
        self.assertEqual(snap["ceiling_suite_cap"], 3)

    def test_unreadable_probe_writes_nothing(self):
        self.assertIsNone(hc.auto_tick(self.dir, None, None, FIXED))
        self.assertIsNone(hc.auto_tick(self.dir, {"logical": 4}, None, FIXED))
        self.assertFalse((self.dir / "headroom.json").exists())

    def test_snapshot_never_lowers_below_fixed(self):
        (self.dir / "headroom.json").write_text(
            json.dumps({"ts": time.time(), "ceiling_suite_cap": 1}), encoding="utf-8")
        self.assertEqual(hc.suite_cap(), 3)

    def test_suite_cap_zero_stays_off(self):
        os.environ["NUCLEOS_HEAVY_SUITE_CAP"] = "0"
        self.ticks(IDLE, 100)
        self.assertEqual(hc.suite_cap(), 0)


class Headroom(Base):
    def test_format_and_atomic_write(self):
        snap = hc.auto_tick(self.dir, IDLE, {"busy_pct": 10, "queue": 0.2, "write_mb": 5},
                            FIXED, now=1000.0)
        self.assertEqual(json.loads((self.dir / "headroom.json").read_text()), snap)
        for k in ("v", "ts", "ram_avail_gb", "ram_total_gb", "logical", "idle_cores",
                  "disk_busy_pct", "disk_queue", "write_mb", "f", "auto", "ceiling_suite_cap",
                  "ceiling_max_jobs", "ceiling_target_slots"):
            self.assertIn(k, snap)
        self.assertEqual(set(snap["auto"]), {"suite_cap", "max_jobs", "target_slots"})
        for meta in snap["auto"].values():
            self.assertEqual(set(meta), {"H", "f", "fixed", "last_change", "reason"})
        self.assertEqual(list(self.dir.glob("*.tmp")), [])
        self.assertTrue((self.dir / "auto.json").exists())

    def test_state_persists_between_ticks(self):
        hc.auto_tick(self.dir, IDLE, None, FIXED, now=1000.0)
        st = json.loads((self.dir / "auto.json").read_text())
        self.assertEqual(st["v"], 1)
        self.assertEqual(st["numbers"]["suite_cap"]["calm_since"], 1000.0)
        hc.auto_tick(self.dir, IDLE, None, FIXED, now=1030.0)
        snap = json.loads((self.dir / "headroom.json").read_text())
        self.assertEqual(snap["ceiling_suite_cap"], 4)

    def test_disk_queue_blocks_rise(self):
        snap, _ = self.ticks(IDLE, 200, disk={"busy_pct": 5, "queue": 12})
        self.assertEqual(snap["f"], 0.0)
        self.assertEqual(snap["ceiling_suite_cap"], 3)

    def test_write_pressure_holds_suite_cap_only(self):
        snap, _ = self.ticks(IDLE, 200, disk={"busy_pct": 5, "queue": 0, "write_mb": 450})
        self.assertEqual(snap["ceiling_suite_cap"], 3)
        self.assertGreater(snap["ceiling_max_jobs"], 4)


class ProbeAndStatus(Base):
    def run_main(self, argv):
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            rc = heavy.main(argv)
        return rc, buf.getvalue()

    def test_probe_writes_headroom_and_exits_zero(self):
        os.environ["NUCLEOS_HEAVY_FAKE_PROBE"] = json.dumps(IDLE)
        os.environ["NUCLEOS_HEAVY_FAKE_DISK"] = json.dumps({"busy_pct": 3, "queue": 0.1})
        rc, out = self.run_main(["probe"])
        self.assertEqual(rc, 0)
        self.assertEqual(json.loads(out.strip().splitlines()[-1])["logical"], 32)
        self.assertTrue((self.dir / "headroom.json").exists())

    def test_probe_fails_open(self):
        with mock.patch.object(hc, "dynamic_probe", return_value=None):
            with mock.patch.object(heavy, "_cost_mod", return_value=hc):
                rc, out = self.run_main(["probe"])
        self.assertEqual(rc, 0)
        self.assertIn("fixed", out)
        self.assertFalse((self.dir / "headroom.json").exists())

    def test_status_shows_each_auto_number(self):
        rc, out = self.run_main(["status"])
        self.assertEqual(rc, 0)
        for n in ("suite_cap", "max_jobs", "target_slots", "cap_max"):
            line = next(ln for ln in out.splitlines() if ln.startswith(f"auto {n}:"))
            self.assertIn("mode=fixed", line)
            self.assertIn("reason:", line)

    def test_status_shows_effective_value_in_auto(self):
        os.environ["NUCLEOS_HEAVY_SUITE_CAP_MODE"] = "auto"
        self.ticks(IDLE, 150)
        _rc, out = self.run_main(["status"])
        line = next(ln for ln in out.splitlines() if ln.startswith("auto suite_cap:"))
        self.assertIn("mode=auto", line)
        self.assertIn("H=8", line)
        self.assertNotIn("auto suite_cap: 3 ", line)

    def test_suite_cap_refusal_reports_the_effective_value(self):
        os.environ["NUCLEOS_HEAVY_SUITE_CAP_MODE"] = "auto"
        self.ticks(IDLE, 150)
        cap = hc.suite_cap()
        self.assertGreater(cap, 3)
        suite = "cargo|nextest|nucleos-base+nucleos-core|a|c"
        ok, adm = hc.dynamic_fit(cap, IDLE, 999.0, 40, True, head_cls=suite, suites_held=cap)
        self.assertFalse(ok)
        self.assertEqual(adm["rule"], "suite_cap")
        self.assertEqual(adm["suite_cap"], cap)


class HeldSuites(Base):
    ARGV = ["cargo", "nextest", "run", "--workspace", "--profile", "ci"]

    def test_nextest_value_flags_are_not_filters(self):
        self.assertTrue(hc.is_suite_argv(self.ARGV))
        self.assertTrue(hc.is_suite_argv(
            ["cargo", "nextest", "run", "-p", "a", "-p", "b", "-j", "8"]))
        self.assertFalse(hc.is_suite_argv(["cargo", "nextest", "run", "--workspace", "my_test"]))
        self.assertFalse(hc.is_suite_argv(["cargo", "check", "--workspace"]))
        self.assertFalse(hc.is_suite_argv(["cargo", "nextest", "run", "-p", "a"]))

    def test_three_nextest_held_count_three(self):
        # The classifier called `--profile ci` runs filtered (class f), so they used to count 0.
        recs = [{"cls": "cargo|nextest|ws|f|c", "argv": self.ARGV, "weight": 1} for _ in range(3)]
        self.assertEqual(hc.held_suites(recs), 3)
        self.assertEqual(hc.held_suites([(Path("x"), r) for r in recs]), 3)

    def test_filtered_runs_still_do_not_count(self):
        recs = [{"cls": "cargo|nextest|ws|f|c",
                 "argv": ["cargo", "nextest", "run", "--workspace", "some_filter"]}]
        self.assertEqual(hc.held_suites(recs), 0)
        self.assertEqual(hc.held_suites([{"cls": "cargo|nextest|ws|a|c"}]), 1)

    def test_status_says_three_held(self):
        me = os.getpid()
        _, ctime = heavy.proc_identity(me)
        for i in range(3):
            p = self.dir / "held" / f"{i}.json"
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(json.dumps({"pid": me, "ctime": ctime, "weight": 1,
                                     "cls": "cargo|nextest|ws|f|c", "argv": self.ARGV}),
                         encoding="utf-8")
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            heavy.main(["status"])
        self.assertIn("suites: 3 held", buf.getvalue())


if __name__ == "__main__":
    unittest.main()
