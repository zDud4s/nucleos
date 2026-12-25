#!/usr/bin/env python3
"""Tests for the heavy broker's head-of-queue reservation: a queue head that waited
NUCLEOS_HEAVY_HEAD_RESERVE_S (default 600, 0 = off) refuses any waiter whose admission ahead of it
would leave less than the head's predicted RAM and cores; a younger head refuses nothing.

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

    def test_bypasser_eating_the_head_cores_is_denied_with_head_reserve(self) -> None:
        ok, _ = self.waiter(pred_cores=30, pred_mem_mb=100)
        self.assertFalse(ok)
        rows = [json.loads(x) for x in
                (self.state / "denials.jsonl").read_text(encoding="utf-8").splitlines()]
        self.assertTrue(any(r["adm"]["why"] == ["head_reserve"] for r in rows), rows)

    def test_bypasser_leaving_room_is_admitted(self) -> None:
        ok, rec = self.waiter(pred_cores=2, pred_mem_mb=100)
        self.assertTrue(ok)
        self.assertEqual(rec["adm"]["bypass_of"], self.holder.pid)

    def test_disabled_admits_the_greedy_bypasser(self) -> None:
        os.environ["NUCLEOS_HEAVY_HEAD_RESERVE_S"] = "0"
        ok, _ = self.waiter(pred_cores=30, pred_mem_mb=100)
        self.assertTrue(ok)


if __name__ == "__main__":
    unittest.main()
