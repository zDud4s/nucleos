#!/usr/bin/env python3
"""Pure-function tests for the broker-throughput change in `scripts/heavy_cost.py`: the suite cap
and the held-jobs ceiling are derived from the machine instead of fixed (4 and 12), the settle
window shrinks while there is plenty of headroom, and a full suite's child gets a CPU share.

    python -m pytest -q scripts/heavy_tests/test_heavy_throughput_cost.py

Hermetic: no broker runs, the probe is a dict, the state dir is a temp dir.
"""

from __future__ import annotations

import importlib.util
import os
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("heavy_cost_throughput", ROOT / "scripts" / "heavy_cost.py")
hc = importlib.util.module_from_spec(spec)
spec.loader.exec_module(hc)

SUITE = "cargo|nextest|nucleos-base+nucleos-core|a|c"
ENV_KEYS = ("NUCLEOS_HEAVY_SUITE_CAP", "NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS", "NUCLEOS_HEAVY_SETTLE_S",
            "NUCLEOS_HEAVY_MIN_AVAIL_MB", "NUCLEOS_HEAVY_MIN_IDLE_CORES", "NUCLEOS_HEAVY_DIR",
            "NUCLEOS_HEAVY_CPU_SHARE")


def probe(logical=32, busy=2.0, avail=40000, total=65536) -> dict:
    return {"logical": logical, "total_mb": total, "avail_mb": avail, "busy_cores": busy}


class Base(unittest.TestCase):
    def setUp(self):
        p = mock.patch.dict(os.environ)
        p.start()
        self.addCleanup(p.stop)
        for k in ENV_KEYS:
            os.environ.pop(k, None)
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        os.environ["NUCLEOS_HEAVY_DIR"] = self.tmp.name  # never the real config.json


class SuiteCapDerived(Base):
    def test_default_is_3_whatever_cpus_and_idleness(self):
        for logical in (4, 16, 32, 64):
            for busy in (0.0, float(logical)):
                self.assertEqual(hc.suite_cap(probe(logical, busy=busy, avail=60000)), 3)
        with mock.patch.object(hc.os, "cpu_count", return_value=64):
            self.assertEqual(hc.suite_cap(), 3)
            self.assertEqual(hc.suite_cap(None), 3)
        self.assertEqual(hc.suite_cap_source(probe(avail=60000)), (3, "default"))

    def test_free_ram_never_lowers_it(self):
        for avail in (60000, 10000, 1000):
            self.assertEqual(hc.suite_cap_source(probe(avail=avail)), (3, "default"))

    def test_env_verbatim_and_zero_off_and_garbage_derives(self):
        p = probe(32, busy=2.0)
        os.environ["NUCLEOS_HEAVY_SUITE_CAP"] = "5"
        self.assertEqual(hc.suite_cap(p), 5)
        self.assertEqual(hc.suite_cap(probe(32, busy=30.0)), 5)  # whatever the machine says
        os.environ["NUCLEOS_HEAVY_SUITE_CAP"] = "0"
        self.assertEqual(hc.suite_cap(p), 0)
        for bad in ("lots", "-1", "", "2.5"):
            os.environ["NUCLEOS_HEAVY_SUITE_CAP"] = bad
            self.assertEqual(hc.suite_cap(probe(32, busy=2.0, avail=60000)), 3, bad)

    def test_dynamic_fit_denies_at_derived_cap_and_names_it(self):
        p = probe(32, busy=2.0, avail=60000)  # default cap 3
        ok, adm = hc.dynamic_fit(3, p, 999.0, 12, True, head_cls=SUITE, suites_held=3)
        self.assertFalse(ok)
        self.assertEqual(adm["rule"], "suite_cap")
        self.assertEqual(adm["why"], ["suite_cap"])
        self.assertEqual((adm["suites_held"], adm["suite_cap"]), (3, 3))
        ok, adm = hc.dynamic_fit(2, p, 999.0, 12, True, head_cls=SUITE, suites_held=2)
        self.assertTrue(ok, adm)
        self.assertEqual(adm["rule"], "room")
        # The held-jobs ceiling still bounds it: ceiling 2 caps the 3 at 2.
        ok, adm = hc.dynamic_fit(2, p, 999.0, 2, True, head_cls=SUITE, suites_held=2)
        self.assertFalse(ok)
        self.assertEqual((adm["rule"], adm["suite_cap"]), ("suite_cap", 2))
        # Another class is never capped by it.
        ok, _ = hc.dynamic_fit(9, p, 999.0, 12, True, head_cls="cargo|check|ws|a|c", suites_held=9)
        self.assertTrue(ok)


class MaxJobsDerived(Base):
    def test_half_logical_vs_ram_bound(self):
        cases = (
            (probe(8, total=65536), 4),       # half of 8; RAM alone would say 11
            (probe(16, total=65536), 8),
            (probe(32, total=65536), 11),     # RAM bound: round(65536 / 6144) = 11
            (probe(32, total=16384), 4),      # RAM below the floor of 4
            (probe(64, total=131072), 21),    # no 12 cap any more
            (probe(128, total=524288), 64),   # half of 128 < round(85.3)
            (probe(4, total=65536), 2),       # tiny machine: half of 4, below the old floor
        )
        for p, want in cases:
            self.assertEqual(hc.dynamic_max_jobs(p), want, p)

    def test_config_and_env_still_override(self):
        p = probe(64, total=131072)
        os.environ["NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS"] = "7"
        self.assertEqual(hc.dynamic_max_jobs(p), 7)
        hc.write_config({"max_jobs": 3})
        self.assertEqual(hc.dynamic_max_jobs(p), 3)
        hc.write_config({"max_jobs": None})
        self.assertEqual(hc.dynamic_max_jobs(p), 7)
        del os.environ["NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS"]
        self.assertEqual(hc.dynamic_max_jobs(p), 21)  # derivation is back

    def test_unknown_logical_keeps_old_ram_rule(self):
        self.assertEqual(hc.dynamic_max_jobs({"total_mb": 65536}), 11)
        self.assertEqual(hc.dynamic_max_jobs({"total_mb": 16384}), 4)
        self.assertEqual(hc.dynamic_max_jobs({"total_mb": 262144}), 12)  # old cap of 12
        self.assertEqual(hc.dynamic_max_jobs(None), 12)
        self.assertEqual(hc.dynamic_max_jobs({}), 12)


class SettleWindow(Base):
    P = probe(32, busy=2.0)  # floor = min(6144, 16384) = 6144 MB

    def test_full_window_with_little_headroom(self):
        # Nothing idle and RAM at the floor: headroom 0, the whole 8 s.
        self.assertAlmostEqual(hc.settle_window(6144, 0.0, self.P), 8.0)
        # A sliver of headroom hardly shortens it (1 idle core of 32, 856 MB above the floor).
        w = hc.settle_window(7000, 1.0, self.P)
        self.assertTrue(7.5 <= w <= 8.0, w)
        self.assertTrue(hc.settle_needed(7000, 1.0, self.P))

    def test_shortened_with_large_headroom_never_zero(self):
        # Quarter of the cores idle, plenty of RAM: halfway down the ramp, 8 -> 3 s.
        self.assertAlmostEqual(hc.settle_window(40000, 8.0, self.P), 5.5, places=1)
        # From half the machine free the window sits on its 3 s floor, never 0.
        self.assertAlmostEqual(hc.settle_window(60000, 30.0, self.P), 3.0)
        self.assertAlmostEqual(hc.settle_window(65536, 32.0, self.P), 3.0)
        self.assertTrue(hc.settle_needed(60000, 30.0, self.P))
        # The window is the narrower of the CPU and the RAM headroom.
        self.assertAlmostEqual(hc.settle_window(7000, 30.0, self.P), hc.settle_window(7000, 1.0, self.P),
                               places=1)
        # n_held is accepted (the argument is optional).
        self.assertAlmostEqual(hc.settle_window(60000, 30.0, self.P, n_held=5), 3.0)

    def test_env_value_verbatim_zero_off(self):
        os.environ["NUCLEOS_HEAVY_SETTLE_S"] = "2"
        self.assertEqual(hc.settle_window(60000, 30.0, self.P), 2.0)
        self.assertEqual(hc.settle_window(6144, 0.0, self.P), 2.0)
        self.assertTrue(hc.settle_needed(60000, 30.0, self.P))
        os.environ["NUCLEOS_HEAVY_SETTLE_S"] = "0"
        self.assertEqual(hc.settle_window(60000, 30.0, self.P), 0.0)
        self.assertFalse(hc.settle_needed(60000, 30.0, self.P))
        self.assertFalse(hc.settle_needed(6144, 0.0, self.P))
        # Garbage or negative: derived again.
        for bad in ("abc", "-3", ""):
            os.environ["NUCLEOS_HEAVY_SETTLE_S"] = bad
            self.assertAlmostEqual(hc.settle_window(6144, 0.0, self.P), 8.0, msg=bad)

    def test_dynamic_fit_uses_the_scaled_window(self):
        # Quiet and roomy: the window is 3 s.
        ok, adm = hc.dynamic_fit(1, self.P, 2.0, 12, True)
        self.assertFalse(ok)
        self.assertEqual(adm["why"], ["settle"])
        ok, _ = hc.dynamic_fit(1, self.P, 3.5, 12, True)
        self.assertTrue(ok)
        # 3 of 32 cores idle (headroom ~0.09): the window is ~7 s, 5 s is not enough.
        tight = probe(32, busy=29.0)
        ok, adm = hc.dynamic_fit(1, tight, 5.0, 12, True)
        self.assertFalse(ok)
        self.assertEqual(adm["why"], ["settle"])
        ok, _ = hc.dynamic_fit(1, tight, 8.5, 12, True)
        self.assertTrue(ok)
        # Window off: nothing to wait for.
        os.environ["NUCLEOS_HEAVY_SETTLE_S"] = "0"
        ok, _ = hc.dynamic_fit(1, tight, 0.0, 12, True)
        self.assertTrue(ok)


class CpuShare(Base):
    def test_share_floor_2_and_split_by_suites(self):
        self.assertEqual(hc.cpu_share(32, 0), 32)   # nobody else: the whole machine
        self.assertEqual(hc.cpu_share(32, 1), 32)
        self.assertEqual(hc.cpu_share(32, 2), 16)
        self.assertEqual(hc.cpu_share(32, 4), 8)
        self.assertEqual(hc.cpu_share(32, 5), 6)    # floor division
        self.assertEqual(hc.cpu_share(32, 16), 2)
        self.assertEqual(hc.cpu_share(32, 40), 2)   # floor of 2
        self.assertEqual(hc.cpu_share(3, 5), 2)
        self.assertEqual(hc.cpu_share(1, 1), 2)

    def test_derived_target_slots(self):
        import os
        from unittest import mock
        for pct, want in (("0", 6), ("89.9", 6), ("90", 5), ("99", 5)):
            with mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_FAKE_DISK_PCT": pct}):
                for logical in (4, 32, 64):
                    self.assertEqual(hc.derived_target_slots(logical), want, (pct, logical))
        with mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_FAKE_DISK_PCT": "junk"}):
            self.assertEqual(hc.derived_target_slots(32), 6)

    def test_logical_of_reads_the_probe(self):
        self.assertEqual(hc.logical_of(probe(24)), 24)

if __name__ == "__main__":
    unittest.main()
