#!/usr/bin/env python3
"""Tests for the heavy broker's head-of-queue reservation: a queue head that waited
NUCLEOS_HEAVY_HEAD_RESERVE_S (default 600, 0 = off) refuses any waiter whose admission ahead of it
would leave less than the head's predicted RAM and cores; a younger head refuses nothing, and
neither does a head held only by the full-suite cap (it cannot start until a suite slot frees).

    python -m pytest -q scripts/heavy_tests/test_heavy_head_reserve.py
"""

from __future__ import annotations

import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
HEAVY = ROOT / "scripts" / "heavy.py"

SUITE = "cargo|nextest|nucleos-base+nucleos-core|a|c"
SMALL = "cargo|check|nucleos-core|a|c"


def load_heavy():
    spec = importlib.util.spec_from_file_location("heavy_head_reserve_under_test", HEAVY)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def probe(avail=40000, busy=2.0):
    return {"logical": 32, "total_mb": 64000, "avail_mb": avail, "busy_cores": busy}


class HeadReserve(unittest.TestCase):
    def setUp(self) -> None:
        patcher = mock.patch.dict(os.environ)
        patcher.start()
        self.addCleanup(patcher.stop)
        for k in list(os.environ):
            if k.startswith("NUCLEOS_HEAVY") and k != "NUCLEOS_HEAVY_LOCAL":
                os.environ.pop(k)
        os.environ["NUCLEOS_HEAVY_SETTLE_S"] = "0"
        os.environ["NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS"] = "12"
        os.environ["NUCLEOS_HEAVY_SUITE_CAP"] = "8"  # above the 4 held: the cap holds nobody
        self.heavy = load_heavy()
        self.hc = self.heavy._cost_mod()
        self.held = [(Path(f"h{i}"), {"pid": 1, "weight": 1, "cls": SUITE, "admitted_at": 1.0})
                     for i in range(4)]

    def order(self, age_s: float, **head):
        name = f"1-{time.time_ns() - int(age_s * 1e9)}-77"
        return [(Path(name), {"pid": 77, "weight": 1, "cls": SUITE, **head})]

    def refused(self, order, p=None, **rec) -> bool:
        return self.heavy._head_reserved(
            self.hc, order, {"cls": SMALL, **rec}, self.held, p or probe(), 12, True)

    def test_old_head_refuses_a_bypasser_that_eats_its_cores(self) -> None:
        order = self.order(700, pred_cores=8, pred_mem_mb=1000)
        self.assertTrue(self.refused(order, pred_cores=30, pred_mem_mb=100))

    def test_old_head_refuses_a_bypasser_that_eats_its_ram(self) -> None:
        order = self.order(700, pred_cores=2, pred_mem_mb=30000)
        self.assertTrue(self.refused(order, pred_cores=1, pred_mem_mb=5000))

    def test_bypasser_that_leaves_room_passes(self) -> None:
        order = self.order(700, pred_cores=8, pred_mem_mb=30000)
        self.assertFalse(self.refused(order, pred_cores=2, pred_mem_mb=100))

    def test_head_held_only_by_the_suite_cap_reserves_nothing(self) -> None:
        os.environ["NUCLEOS_HEAVY_SUITE_CAP"] = "4"
        order = self.order(700, pred_cores=8, pred_mem_mb=30000)
        self.assertFalse(self.refused(order, pred_cores=30, pred_mem_mb=10000))

    def test_head_short_of_ram_still_reserves(self) -> None:
        order = self.order(700, pred_cores=2, pred_mem_mb=38000)
        self.assertTrue(self.refused(order, pred_cores=1, pred_mem_mb=100))
        os.environ["NUCLEOS_HEAVY_SUITE_CAP"] = "4"  # at the cap AND short of RAM
        self.assertTrue(self.refused(order, pred_cores=1, pred_mem_mb=100))

    def earlier_fits(self, order, earlier: dict) -> bool:
        queue = order + [(Path("2-2-78"), {"pid": 78, "cls": SMALL, **earlier}),
                         (Path("2-3-79"), {"pid": 79, "cls": SMALL})]
        return self.heavy._earlier_bypass_fits(
            self.hc, queue, "2-3-79", self.held, probe(), None, float("inf"), True)

    def test_nobody_defers_to_an_earlier_job_the_reservation_refuses(self) -> None:
        order = self.order(700, pred_cores=8, pred_mem_mb=1000)
        self.assertFalse(self.earlier_fits(order, {"pred_cores": 30, "pred_mem_mb": 100}))
        self.assertTrue(self.earlier_fits(order, {"pred_cores": 2, "pred_mem_mb": 100}))

    def test_young_head_refuses_nothing(self) -> None:
        order = self.order(60, pred_cores=8, pred_mem_mb=30000)
        self.assertFalse(self.refused(order, pred_cores=30, pred_mem_mb=5000))

    def test_zero_disables_and_env_tunes(self) -> None:
        order = self.order(700, pred_cores=8, pred_mem_mb=1000)
        os.environ["NUCLEOS_HEAVY_HEAD_RESERVE_S"] = "0"
        self.assertFalse(self.refused(order, pred_cores=30))
        os.environ["NUCLEOS_HEAVY_HEAD_RESERVE_S"] = "800"  # not yet reached
        self.assertFalse(self.refused(order, pred_cores=30))
        os.environ["NUCLEOS_HEAVY_HEAD_RESERVE_S"] = "600"
        self.assertTrue(self.refused(order, pred_cores=30))

    def test_default_is_ten_minutes_and_garbage_takes_it(self) -> None:
        self.assertEqual(self.heavy.head_reserve_s(), 600.0)
        os.environ["NUCLEOS_HEAVY_HEAD_RESERVE_S"] = "soon"
        self.assertEqual(self.heavy.head_reserve_s(), 600.0)


class HeadReserveAdmission(unittest.TestCase):
    """End to end through acquire_token: the denial carries why `head_reserve`."""

    def setUp(self) -> None:
        patcher = mock.patch.dict(os.environ)
        patcher.start()
        self.addCleanup(patcher.stop)
        for k in list(os.environ):
            if k.startswith("NUCLEOS_HEAVY") and k != "NUCLEOS_HEAVY_LOCAL":
                os.environ.pop(k)
        self.tmp = Path(tempfile.mkdtemp(prefix="heavy-reserve-"))
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.state = self.tmp / "state"
        os.environ.update(NUCLEOS_HEAVY_DIR=str(self.state), NUCLEOS_HEAVY_SETTLE_S="0",
                          NUCLEOS_HEAVY_POLL_S="0.05", NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS="12",
                          NUCLEOS_HEAVY_SUITE_CAP="4",  # the default cap is derived now
                          NUCLEOS_HEAVY_FAKE_PROBE=json.dumps(probe()))
        self.heavy = load_heavy()
        self.holder = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(120)"])
        self.addCleanup(lambda: (self.holder.kill(), self.holder.wait()))
        self.holder_ctime = self.heavy.proc_identity(self.holder.pid)[1]
        (self.state / "held").mkdir(parents=True)
        (self.state / "queue").mkdir(parents=True)
        for i in range(4):
            f = self.state / "held" / f"h{i}"
            f.write_text(json.dumps({"pid": self.holder.pid, "ctime": self.holder_ctime, "weight": 1, "cls": SUITE,
                                     "admitted_at": 1.0}), encoding="utf-8")
            os.utime(f, (1000, 1000))
        # Arrival stamp 1000 ns after the epoch: the head has waited far over 600 s.
        (self.state / "queue" / f"1-1000-{self.holder.pid}").write_text(json.dumps(
            {"pid": self.holder.pid, "ctime": self.holder_ctime, "weight": 1, "prio": 1, "cls": SUITE, "pred_cores": 8,
             "pred_mem_mb": 1000}), encoding="utf-8")

    def waiter(self, **extra):
        _, ctime = self.heavy.proc_identity(os.getpid())
        rec = {"pid": os.getpid(), "ctime": ctime, "weight": 1, "prio": 1, "cls": SMALL, **extra}
        ok, _ = self.heavy.acquire_token(self.state, rec, 1.5)
        return ok, rec

    def big_head(self) -> None:
        """A head that fits now, but not next to a bypasser that takes 10 GB of the 40 GB free."""
        f = self.state / "queue" / f"1-1000-{self.holder.pid}"
        f.write_text(json.dumps({**json.loads(f.read_text(encoding="utf-8")),
                                 "pred_mem_mb": 30000}), encoding="utf-8")

    def test_suite_cap_head_reserves_no_ram_from_a_small_job(self) -> None:
        self.big_head()
        ok, rec = self.waiter(pred_cores=30, pred_mem_mb=10000)
        self.assertTrue(ok)
        self.assertEqual(rec["adm"]["bypass_of"], self.holder.pid)

    def test_a_later_suite_never_overtakes_the_head_suite(self) -> None:
        ok, _ = self.waiter(cls=SUITE, pred_cores=2, pred_mem_mb=100)
        self.assertFalse(ok)
        next((self.state / "held").iterdir()).unlink()  # a suite slot frees: the head's turn
        ok, _ = self.waiter(cls=SUITE, pred_cores=2, pred_mem_mb=100)
        self.assertFalse(ok)


if __name__ == "__main__":
    unittest.main()
