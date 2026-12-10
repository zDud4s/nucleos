#!/usr/bin/env python3
"""Tests for the target-pool free-space floor (`scripts/heavy_disk.py`, ticket #681).

Free space is faked: it grows by 10 GB for every watched path that no longer exists, so each
test says exactly which removal reaches the floor. Everything lives in temp dirs
(NUCLEOS_HEAVY_TD_ROOT); no real pool dir is touched and nothing is compiled.
"""

from __future__ import annotations

import importlib.util
import io
import os
import sys
import tempfile
import time
import unittest
from contextlib import redirect_stderr
from pathlib import Path
from unittest import mock

SCRIPTS = Path(__file__).resolve().parent.parent


def _load(name: str):
    spec = importlib.util.spec_from_file_location(name + "_floor_under_test", SCRIPTS / f"{name}.py")
    mod = importlib.util.module_from_spec(spec)
    sys.modules.setdefault(spec.name, mod)
    spec.loader.exec_module(mod)
    return mod


class FloorTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        t = Path(self.tmp.name)
        self.root = t / "td"
        self.state = t / "state"
        self.root.mkdir()
        self.state.mkdir()
        p = mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_TD_ROOT": str(self.root),
                                         "NUCLEOS_HEAVY_TARGET_SLOTS": "3"})
        p.start()
        self.addCleanup(p.stop)
        os.environ.pop("NUCLEOS_HEAVY_MIN_FREE_GB", None)
        sys.path.insert(0, str(SCRIPTS))
        self.addCleanup(sys.path.remove, str(SCRIPTS))
        self.heavy = _load("heavy")
        self.disk = _load("heavy_disk")
        self.watch: list[Path] = []
        (self.state / "target-slots").mkdir()
        for k in (1, 2, 3):
            inc = self.root / f".cargo-target-pool-{k}" / "debug" / "incremental"
            (inc / "x").mkdir(parents=True)
            (inc / "x" / "f.bin").write_bytes(b"1")
            (self.root / f".cargo-target-pool-{k}" / "debug" / "deps").mkdir()

    def rec(self, k, **kw):
        base = {"pid": None, "last_worktree": f"wt{k}", "acquired": float(k), "released": float(k)}
        base.update(kw)
        self.heavy._write_slot(self.state, k, base)

    def inc(self, k) -> Path:
        return self.root / f".cargo-target-pool-{k}" / "debug" / "incremental"

    def slot(self, k) -> Path:
        return self.root / f".cargo-target-pool-{k}"

    def free_fn(self, _root) -> float:
        return 10.0 + 10.0 * sum(1 for p in self.watch if not p.exists())

    def run_floor(self, floor, lease_k=3):
        for k in (1, 2, 3):
            if not (self.state / "target-slots" / f"{k}.json").exists():
                self.rec(k)
        buf = io.StringIO()
        lease = (lease_k, str(self.slot(lease_k)), None)
        with redirect_stderr(buf):
            self.disk.ensure_floor(self.state, lease, vars(self.heavy), self.free_fn, floor)
        return buf.getvalue()

    def test_default_is_off_under_td_root_and_30_otherwise(self) -> None:
        self.assertEqual(self.disk.min_free_gb(), 0.0)
        with mock.patch.dict(os.environ):
            os.environ.pop("NUCLEOS_HEAVY_TD_ROOT")
            self.assertEqual(self.disk.min_free_gb(), 30.0)
            os.environ["NUCLEOS_HEAVY_MIN_FREE_GB"] = "0"
            self.assertEqual(self.disk.min_free_gb(), 0.0)

    def test_above_floor_removes_nothing(self) -> None:
        self.watch = [self.inc(1)]
        self.assertEqual(self.run_floor(5), "")
        self.assertTrue(self.inc(1).exists())

    def test_off_removes_nothing(self) -> None:
        self.assertEqual(self.run_floor(0), "")
        self.assertTrue(self.inc(1).exists())

    def test_incremental_of_lru_free_slot_first_and_stops(self) -> None:
        self.rec(1, released=5.0)
        self.rec(2, released=1.0)  # least recently used
        self.watch = [self.inc(2)]
        out = self.run_floor(20)
        self.assertFalse(self.inc(2).exists())
        self.assertTrue(self.inc(1).exists())
        self.assertTrue(self.inc(3).exists())
        self.assertTrue(self.slot(2).exists())
        self.assertEqual(out.count("removed"), 1)
        self.assertIn("10.0 GB -> 20.0 GB", out)

    def test_busy_and_pinned_slots_are_never_touched(self) -> None:
        me = os.getpid()
        self.rec(1, pid=me, ctime=self.heavy.proc_identity(me)[1])  # busy
        self.rec(2, session=me, session_ctime=self.heavy.proc_identity(me)[1])  # pinned
        self.watch = [self.inc(1), self.inc(2), self.slot(1), self.slot(2)]
        out = self.run_floor(1000)
        self.assertTrue(self.slot(1).exists() and self.slot(2).exists())
        self.assertTrue(self.inc(1).exists() and self.inc(2).exists())
        self.assertIn("building anyway", out)

    def test_leased_slot_incremental_before_whole_free_slots(self) -> None:
        self.rec(3, pid=os.getpid(), ctime=self.heavy.proc_identity(os.getpid())[1])
        self.watch = [self.inc(1), self.inc(2), self.inc(3)]
        self.run_floor(40)  # 10 + three removals
        self.assertFalse(self.inc(3).exists())
        for k in (1, 2, 3):
            self.assertTrue(self.slot(k).exists())

    def test_whole_slots_last_lru_and_forgotten(self) -> None:
        self.rec(1, released=9.0)
        self.rec(2, released=1.0)
        self.rec(3, pid=os.getpid(), ctime=self.heavy.proc_identity(os.getpid())[1])
        forgotten: list[str] = []
        h = dict(vars(self.heavy))
        h["registry_forget"] = lambda d, t: forgotten.append(t)
        self.watch = [self.inc(1), self.inc(2), self.inc(3), self.slot(2)]
        buf = io.StringIO()
        with redirect_stderr(buf):
            self.disk.ensure_floor(self.state, (3, str(self.slot(3)), None), h, self.free_fn, 50)
        self.assertFalse(self.slot(2).exists())
        self.assertTrue(self.slot(1).exists())  # floor met before it
        self.assertTrue(self.slot(3).exists())  # the leased slot is never removed whole
        self.assertEqual(len(forgotten), 1)
        # claim released; affinity cleared for the emptied slot only
        r2 = self.heavy._read_slot(self.state, 2)
        self.assertIsNone(r2.get("pid"))
        self.assertIsNone(r2.get("last_worktree"))
        self.assertEqual(self.heavy._read_slot(self.state, 1).get("last_worktree"), "wt1")

    def test_claim_blocks_leasing_during_delete(self) -> None:
        seen: list = []
        real_rm = self.disk._rm

        def spy(path):
            seen.append(self.heavy.try_lease_slot(self.state, "other-wt", only=2))
            real_rm(path)

        self.rec(2, released=0.5)
        self.watch = [self.inc(2)]
        with mock.patch.object(self.disk, "_rm", spy):
            self.run_floor(20)
        self.assertEqual(seen, [None])
        self.assertIsNotNone(self.heavy.try_lease_slot(self.state, "other-wt", only=2))

    def test_errors_are_swallowed(self) -> None:
        def boom(_r):
            raise OSError("no")
        buf = io.StringIO()
        with redirect_stderr(buf):
            self.disk.ensure_floor(self.state, (1, "x", None), vars(self.heavy), boom, 5)
        self.assertIn("building anyway", buf.getvalue())

    def test_never_deletes_outside_pool_slot_dirs(self) -> None:
        other = self.root / "keep"
        (other / "incremental").mkdir(parents=True)
        self.watch = [self.slot(1), self.slot(2), self.inc(1), self.inc(2), self.inc(3)]
        self.run_floor(1000)
        self.assertTrue((other / "incremental").exists())
        self.assertTrue(self.state.exists())


if __name__ == "__main__":
    unittest.main()
