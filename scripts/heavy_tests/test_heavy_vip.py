#!/usr/bin/env python3
"""Tests for the VIP lane of the heavy broker (prio -1): ordering ahead of aged prio-0 waiters,
one reserved slot above the held-jobs ceiling, no suite cap and no disk rule, while RAM still
gates. Queue file names keep the old `<prio>-<epoch_ns>-<pid>` form for prio 0..2.

    python -m pytest -q scripts/heavy_tests/test_heavy_vip.py
"""

from __future__ import annotations

import importlib.util
import os
import time
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]


def _load(name, rel):
    spec = importlib.util.spec_from_file_location(name, ROOT / "scripts" / rel)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


hc = _load("heavy_cost_vip", "heavy_cost.py")
heavy = _load("heavy_vip_under_test", "heavy.py")

SUITE = "cargo|nextest|nucleos-base+nucleos-core|a|c"
ROOMY = {"logical": 32, "total_mb": 65536, "avail_mb": 40000, "busy_cores": 2.0}
TIGHT = {"logical": 32, "total_mb": 65536, "avail_mb": 500, "busy_cores": 2.0}
DISK = {"busy_pct": 99}


def fit(n_held, ceiling=12, vip=False, p=ROOMY, **kw):
    return hc.dynamic_fit(n_held, p, 999.0, ceiling, True, vip=vip, **kw)


class VipFit(unittest.TestCase):
    def setUp(self):
        patcher = mock.patch.dict(os.environ)
        patcher.start()
        self.addCleanup(patcher.stop)
        for k in ("NUCLEOS_HEAVY_SUITE_CAP", "NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS",
                  "NUCLEOS_HEAVY_DISK_BUSY_PCT"):
            os.environ.pop(k, None)
        os.environ["NUCLEOS_HEAVY_SUITE_CAP"] = "3"

    def test_admitted_at_max_jobs_but_not_above(self):
        self.assertFalse(fit(12)[0])
        ok, adm = fit(12, vip=True)
        self.assertTrue(ok, adm)
        ok, adm = fit(13, vip=True)
        self.assertFalse(ok)
        self.assertIn("ceiling", adm["why"])

    def test_admitted_at_suite_cap_and_with_disk_busy(self):
        ok, adm = fit(3, vip=True, head_cls=SUITE, suites_held=3, disk=DISK)
        self.assertTrue(ok, adm)
        ok, adm = fit(3, head_cls=SUITE, suites_held=3)
        self.assertEqual(adm["rule"], "suite_cap")
        ok, adm = fit(3, disk=DISK)
        self.assertEqual(adm["rule"], "disk")

    def test_ram_still_gates_a_vip(self):
        ok, adm = fit(3, vip=True, p=TIGHT, head_cls=SUITE, suites_held=3, disk=DISK)
        self.assertFalse(ok)
        self.assertIn("ram", adm["why"])

    def test_settle_still_gates_a_vip(self):
        p = {"logical": 32, "total_mb": 65536, "avail_mb": 7000, "busy_cores": 2.0}
        ok, adm = hc.dynamic_fit(3, p, 0.0, 12, True, vip=True)
        if hc.settle_needed(7000, 30.0, p):
            self.assertFalse(ok)
            self.assertIn("settle", adm["why"])

    def test_non_vip_unchanged(self):
        self.assertTrue(fit(11)[0])
        self.assertFalse(fit(12)[0])
        self.assertEqual(fit(3, disk=DISK)[1]["rule"], "disk")
        self.assertEqual(fit(3, head_cls=SUITE, suites_held=3)[1]["rule"], "suite_cap")
        self.assertTrue(fit(0, vip=False)[0])


class VipOrder(unittest.TestCase):
    def setUp(self):
        patcher = mock.patch.dict(os.environ)
        patcher.start()
        self.addCleanup(patcher.stop)
        os.environ.pop("NUCLEOS_HEAVY_QUEUE_AGE_S", None)

    def test_vip_jumps_49_aged_prio0_jobs(self):
        now = time.time_ns()
        items = [(Path(f"0-{now - (10_000 - i) * 10**9 * 60}-{i + 100}"), {"prio": 0, "pid": i})
                 for i in range(49)]
        vip = (Path(f"v-{now}-1"), {"prio": -1, "pid": 1})
        order = heavy._queue_order(items + [vip])
        self.assertEqual(order[0][0].name, vip[0].name)
        self.assertEqual(len(order), 50)

    def test_aged_low_prio_never_reaches_vip(self):
        now = time.time_ns()
        old = (Path(f"2-{now - 10**5 * 10**9}-5"), {"prio": 2, "pid": 5})
        vip = (Path(f"v-{now}-1"), {"prio": -1, "pid": 1})
        self.assertEqual(heavy._queue_order([old, vip])[0][0].name, vip[0].name)

    def test_name_encoding_round_trips(self):
        self.assertEqual(heavy._prio_tag(-1), "v")
        for p in (0, 1, 2):
            self.assertEqual(heavy._prio_tag(p), str(p))
        self.assertEqual(heavy._wkey(Path("v-123-7")), (-1, 123))
        self.assertEqual(heavy._epoch_ns(Path("v-123-7")), 123)

    def test_old_format_names_still_parse(self):
        self.assertEqual(heavy._wkey(Path("0-1700000000000000000-42")), (0, 1700000000000000000))
        self.assertEqual(heavy._wkey(Path("2-55-9")), (2, 55))
        self.assertEqual(heavy._wkey(Path("garbage")), (1, 0))

    def test_int_prio_clamps_to_vip(self):
        self.assertEqual(heavy._int_prio("-1"), -1)
        self.assertEqual(heavy._int_prio(-7), -1)
        self.assertEqual(heavy._int_prio("x"), 1)
        self.assertEqual(heavy._int_prio("0"), 0)

    def test_status_label(self):
        self.assertEqual(heavy._prio_label(-1), "prio=VIP")
        self.assertEqual(heavy._prio_label(1), "prio=1")


if __name__ == "__main__":
    unittest.main()
