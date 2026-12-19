#!/usr/bin/env python3
"""Tests for the heavy broker's per-class full-suite cap (rule `suite_cap`): at most
NUCLEOS_HEAVY_SUITE_CAP (default 3) full `cargo nextest`/`cargo test` suites held at once,
counted for their whole run, because their test phase is process/git/disk bound and the idle-CPU
probe cannot see it. Pure `dynamic_fit` tests, importing scripts/heavy_cost.py.

    python -m pytest -q scripts/heavy_tests/test_heavy_suite_cap.py
"""

from __future__ import annotations

import importlib.util
import os
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("heavy_cost_suite", ROOT / "scripts" / "heavy_cost.py")
hc = importlib.util.module_from_spec(spec)
spec.loader.exec_module(hc)

SUITE = "cargo|nextest|nucleos-base+nucleos-core|a|c"
ROOMY = {"logical": 32, "total_mb": 65536, "avail_mb": 60000, "busy_cores": 2.0}


def fit(suites_held, cls=SUITE, ceiling=12, p=ROOMY, n_held=None, **kw):
    n = suites_held if n_held is None else n_held
    return hc.dynamic_fit(n, p, 999.0, ceiling, True, head_cls=cls,
                          suites_held=suites_held, **kw)


class SuiteCap(unittest.TestCase):
    def setUp(self):
        patcher = mock.patch.dict(os.environ)
        patcher.start()
        self.addCleanup(patcher.stop)
        for k in ("NUCLEOS_HEAVY_SUITE_CAP", "NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS"):
            os.environ.pop(k, None)

    def test_class_detection(self):
        self.assertTrue(hc.is_suite_class(SUITE))
        self.assertTrue(hc.is_suite_class("cargo|test|ws|a|c"))
        self.assertTrue(hc.is_suite_class("cargo|nextest|-|a|n"))
        self.assertFalse(hc.is_suite_class("cargo|nextest|nucleos-core|a|c"))  # one crate
        self.assertFalse(hc.is_suite_class("cargo|nextest|a+b|f|c"))  # filtered
        self.assertFalse(hc.is_suite_class("cargo|check|ws|a|c"))
        self.assertFalse(hc.is_suite_class(None))

    GATE = ["cargo", "nextest", "run", "--target-dir", "X", "-p", "a", "-p", "b", "-p", "c",
            "-p", "d", "--no-fail-fast", "--test-threads", "10"]

    def test_boolean_flag_before_value_flag_is_a_suite(self):
        self.assertTrue(hc.is_suite_argv(self.GATE))

    def test_boolean_flag_then_filter_is_not_a_suite(self):
        self.assertFalse(hc.is_suite_argv(
            ["cargo", "nextest", "run", "-p", "a", "-p", "b", "--no-fail-fast", "my_test"]))

    def test_held_suites_counts_boolean_flag_argv(self):
        self.assertEqual(hc.held_suites([{"argv": self.GATE}, ({}, {"argv": self.GATE})]), 2)

    def test_denied_at_cap_with_room_everywhere_else(self):
        # The default is derived from the machine now (32 logical, quiet, roomy: 4 doubled to
        # 8), so the cap of 4 is pinned explicitly.
        os.environ["NUCLEOS_HEAVY_SUITE_CAP"] = "4"
        ok, adm = fit(4)
        self.assertFalse(ok)
        self.assertEqual(adm["rule"], "suite_cap")
        self.assertEqual(adm["why"], ["suite_cap"])
        self.assertEqual((adm["suites_held"], adm["suite_cap"]), (4, 4))

    def test_admitted_under_cap(self):
        os.environ["NUCLEOS_HEAVY_SUITE_CAP"] = "4"
        ok, adm = fit(3)
        self.assertTrue(ok, adm)
        self.assertEqual(adm["rule"], "room")

    def test_other_classes_not_capped(self):
        ok, _ = fit(5, cls="cargo|check|ws|a|c")
        self.assertTrue(ok)

    def test_env_tunes_and_zero_disables(self):
        os.environ["NUCLEOS_HEAVY_SUITE_CAP"] = "5"
        self.assertTrue(fit(4)[0])
        self.assertFalse(fit(5)[0])
        os.environ["NUCLEOS_HEAVY_SUITE_CAP"] = "0"
        self.assertTrue(fit(9)[0])

    def test_garbage_env_takes_default(self):
        os.environ["NUCLEOS_HEAVY_SUITE_CAP"] = "lots"
        self.assertEqual(hc.suite_cap(ROOMY), 3)

    def test_dynamic_max_jobs_still_bounds_it(self):
        os.environ["NUCLEOS_HEAVY_SUITE_CAP"] = "8"
        ok, adm = fit(2, ceiling=2)
        self.assertFalse(ok)
        self.assertEqual(adm["suite_cap"], 2)

    def test_nothing_held_is_alone(self):
        ok, adm = fit(0, n_held=0)
        self.assertTrue(ok)
        self.assertEqual(adm["rule"], "alone")

    def test_holds_on_unreadable_probe_too(self):
        os.environ["NUCLEOS_HEAVY_SUITE_CAP"] = "4"
        ok, adm = fit(4, p=None)
        self.assertFalse(ok)
        self.assertEqual(adm["rule"], "suite_cap")

    def test_held_suites_counts_weight_one_records(self):
        recs = [{"cls": SUITE, "weight": 1}, ({}, {"cls": SUITE, "weight": 4}),
                {"cls": "cargo|check|ws|a|c"}, "junk", None]
        self.assertEqual(hc.held_suites(recs), 2)
        self.assertEqual(hc.held_suites(None), 0)


if __name__ == "__main__":
    unittest.main()
