#!/usr/bin/env python3
"""Tests for the broker-side admission ceiling (config.json, precedence file > env > default) and
the sustained-disk rule (busy above ~80% over several samples denies heavy admission).

    python -m pytest -q scripts/heavy_tests/test_heavy_ceiling_disk.py
"""

from __future__ import annotations

import importlib.util
import os
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("heavy_cost_cd", ROOT / "scripts" / "heavy_cost.py")
hc = importlib.util.module_from_spec(spec)
spec.loader.exec_module(hc)

ROOMY = {"logical": 32, "total_mb": 65536, "avail_mb": 40000, "busy_cores": 2.0}
ENV_KEYS = ("NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS", "NUCLEOS_HEAVY_DIR",
            "NUCLEOS_HEAVY_DISK_SUSTAINED_PCT", "NUCLEOS_HEAVY_DISK_SUSTAINED_N",
            "NUCLEOS_HEAVY_DISK_SUSTAINED_S", "NUCLEOS_HEAVY_DISK_BUSY_PCT",
            "NUCLEOS_HEAVY_DISK_QUEUE")


class Base(unittest.TestCase):
    def setUp(self):
        p = mock.patch.dict(os.environ)
        p.start()
        self.addCleanup(p.stop)
        for k in ENV_KEYS:
            os.environ.pop(k, None)
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.dir = Path(self.tmp.name)
        os.environ["NUCLEOS_HEAVY_DIR"] = str(self.dir)


class CeilingConfig(Base):
    def test_default_without_file(self):
        # No probe: the old rule (12) stands, logical is unknown.
        self.assertEqual(hc.dynamic_max_jobs(), 12)
        # A probe with a known logical derives min(logical // 2, max(4, round(total / 6144))),
        # with no 12 cap: 64 logical / 128 GB -> min(32, 21) = 21; 16 logical -> 8.
        big = {"logical": 64, "total_mb": 131072, "avail_mb": 90000, "busy_cores": 2.0}
        self.assertEqual(hc.dynamic_max_jobs(big), 21)
        small = {"logical": 16, "total_mb": 131072, "avail_mb": 90000, "busy_cores": 2.0}
        self.assertEqual(hc.dynamic_max_jobs(small), 8)

    def test_file_wins_over_env(self):
        os.environ["NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS"] = "7"
        self.assertEqual(hc.dynamic_max_jobs(), 7)
        hc.write_config({"max_jobs": 3})
        self.assertEqual(hc.dynamic_max_jobs(), 3)
        self.assertEqual(hc.dynamic_max_jobs(ROOMY), 3)

    def test_unset_falls_back_to_env_then_default(self):
        os.environ["NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS"] = "7"
        hc.write_config({"max_jobs": 3})
        hc.write_config({"max_jobs": None})
        self.assertEqual(hc.dynamic_max_jobs(), 7)
        del os.environ["NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS"]
        self.assertEqual(hc.dynamic_max_jobs(), 12)  # no probe: the old default
        self.assertEqual(hc.dynamic_max_jobs(ROOMY), 11)  # 32 logical, 64 GB: derived

    def test_reread_on_change_for_running_process(self):
        hc.write_config({"max_jobs": 3})
        self.assertEqual(hc.dynamic_max_jobs(), 3)
        (self.dir / hc.CONFIG_NAME).write_text('{"max_jobs": 10}', encoding="utf-8")
        self.assertEqual(hc.dynamic_max_jobs(), 10)

    def test_corrupt_or_invalid_file_is_ignored(self):
        os.environ["NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS"] = "7"
        path = self.dir / hc.CONFIG_NAME
        for bad in ("{not json", "[1,2]", '{"max_jobs": 0}', '{"max_jobs": "x"}',
                    '{"max_jobs": true}', '{"max_jobs": -2}', ""):
            path.write_text(bad, encoding="utf-8")
            self.assertEqual(hc.dynamic_max_jobs(), 7, bad)

    def test_write_replaces_corrupt_file(self):
        (self.dir / hc.CONFIG_NAME).write_text("garbage", encoding="utf-8")
        self.assertEqual(hc.write_config({"max_jobs": 5}), {"max_jobs": 5})
        self.assertEqual(hc.dynamic_max_jobs(), 5)

    def test_admission_uses_file_ceiling(self):
        hc.write_config({"max_jobs": 2})
        ok, adm = hc.dynamic_fit(2, ROOMY, 999.0, hc.dynamic_max_jobs(ROOMY), True)
        self.assertFalse(ok)
        self.assertIn("ceiling", adm["why"])


class SustainedDisk(Base):
    def hist(self, *vals, age_step=3.0):
        now = time.time()
        n = len(vals)
        return [[now - (n - 1 - i) * age_step, v] for i, v in enumerate(vals)]

    def fit(self, disk, n_held=1):
        return hc.dynamic_fit(n_held, ROOMY, 999.0, 12, True, disk=disk)

    def test_sustained_80_denies_even_below_instant_threshold(self):
        disk = {"busy_pct": 85, "hist": self.hist(82, 84, 88, 85)}
        ok, adm = self.fit(disk)
        self.assertFalse(ok)
        self.assertEqual(adm["rule"], "disk")
        self.assertEqual(adm["why"], ["disk"])
        self.assertEqual(adm["disk_busy_pct"], 82)

    def test_single_spike_or_short_history_admits(self):
        self.assertTrue(self.fit({"busy_pct": 85, "hist": self.hist(85)})[0])
        self.assertTrue(self.fit({"busy_pct": 85, "hist": self.hist(85, 86, 87)})[0])
        self.assertTrue(self.fit({"busy_pct": 85, "hist": self.hist(20, 85, 86, 87)})[0])
        self.assertTrue(self.fit({"busy_pct": 85})[0])

    def test_dip_in_window_admits(self):
        self.assertTrue(self.fit({"busy_pct": 85, "hist": self.hist(90, 70, 88, 85)})[0])

    def test_old_samples_ignored(self):
        old = [[time.time() - 600 + i, 95] for i in range(5)]
        self.assertIsNone(hc.disk_sustained({"hist": old}))

    def test_env_overrides(self):
        disk = {"busy_pct": 70, "hist": self.hist(70, 72, 75, 71)}
        self.assertTrue(self.fit(disk)[0])
        os.environ["NUCLEOS_HEAVY_DISK_SUSTAINED_PCT"] = "65"
        self.assertFalse(self.fit(disk)[0])
        os.environ["NUCLEOS_HEAVY_DISK_SUSTAINED_PCT"] = "0"  # off
        self.assertTrue(self.fit(disk)[0])
        os.environ["NUCLEOS_HEAVY_DISK_SUSTAINED_PCT"] = "65"
        os.environ["NUCLEOS_HEAVY_DISK_SUSTAINED_N"] = "5"
        self.assertTrue(self.fit(disk)[0])

    def test_nothing_held_still_admits_alone(self):
        disk = {"busy_pct": 99, "hist": self.hist(95, 96, 97, 98)}
        ok, adm = self.fit(disk, n_held=0)
        self.assertTrue(ok)
        self.assertEqual(adm["rule"], "alone")

    def test_instant_rule_unchanged(self):
        ok, adm = self.fit({"busy_pct": 97})
        self.assertFalse(ok)
        self.assertEqual(adm["disk_busy_pct"], 97)

    def test_suite_cap_still_applies_when_disk_ok(self):
        os.environ["NUCLEOS_HEAVY_SUITE_CAP"] = "4"  # the default is derived from the machine now
        cls = "cargo|nextest|nucleos-base+nucleos-core|a|c"
        ok, adm = hc.dynamic_fit(4, ROOMY, 999.0, 12, True, head_cls=cls, suites_held=4,
                                 disk={"busy_pct": 10, "hist": self.hist(10, 10, 10, 10)})
        self.assertFalse(ok)
        self.assertEqual(adm["rule"], "suite_cap")

    def test_probe_records_history(self):
        s = {"busy_pct": 83.0, "queue": None, "disks": ["0"], "ts": time.time()}
        for _ in range(4):
            hc._record_hist(self.dir, s, time.time())
        self.assertEqual(len(s["hist"]), 4)
        self.assertEqual(hc.disk_sustained(s), 83.0)


if __name__ == "__main__":
    unittest.main()
