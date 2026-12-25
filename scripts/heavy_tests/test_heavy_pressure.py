#!/usr/bin/env python3
"""Tests for the heavy broker's head-of-line bypass and runtime pressure guard.

Bypass: a queue head held back only by the full-suite cap (or the disk) lets the first
non-suite waiter go ahead of it; a head refused for RAM, cores, settle or the ceiling keeps the
strict order. Runs `acquire_token` in-process against a throwaway state dir with a fake probe.

Guard: the decisions (who freezes, who thaws, the critical timer, the stall watchdog ignoring
frozen time, admission refusing while a job is frozen) with every Windows call injected; no real
process is suspended.

    python -m pytest scripts/heavy_tests/test_heavy_pressure.py
"""

from __future__ import annotations

import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
HEAVY = ROOT / "scripts" / "heavy.py"
COST = ROOT / "scripts" / "heavy_cost.py"

SUITE = "cargo|nextest|nucleos-base+nucleos-core|a|c"
SMALL = "cargo|check|nucleos-core|a|c"


def load_heavy():
    spec = importlib.util.spec_from_file_location("heavy_pressure_under_test", HEAVY)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def probe(avail=40000, busy=2.0):
    return {"logical": 32, "total_mb": 64000, "avail_mb": avail, "busy_cores": busy}


class Bypass(unittest.TestCase):
    def setUp(self) -> None:
        patcher = mock.patch.dict(os.environ)
        patcher.start()
        self.addCleanup(patcher.stop)
        for k in list(os.environ):
            if k.startswith("NUCLEOS_HEAVY") and k != "NUCLEOS_HEAVY_LOCAL":
                os.environ.pop(k)
        self.tmp = Path(tempfile.mkdtemp(prefix="heavy-bypass-"))
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.state = self.tmp / "state"
        os.environ.update(NUCLEOS_HEAVY_DIR=str(self.state), NUCLEOS_HEAVY_SETTLE_S="0",
                          NUCLEOS_HEAVY_POLL_S="0.05", NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS="12",
                          NUCLEOS_HEAVY_SUITE_CAP="4")  # the default cap is derived now
        self.heavy = load_heavy()
        self.holder = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(120)"])
        self.addCleanup(lambda: (self.holder.kill(), self.holder.wait()))
        self.holder_ctime = self.heavy.proc_identity(self.holder.pid)[1]
        (self.state / "held").mkdir(parents=True)
        (self.state / "queue").mkdir(parents=True)

    def hold(self, n=4, cls=SUITE, **extra):
        for i in range(n):
            f = self.state / "held" / f"h{i}"
            f.write_text(json.dumps({"pid": self.holder.pid, "ctime": self.holder_ctime, "weight": 1, "cls": cls,
                                     "admitted_at": 1.0, **extra}), encoding="utf-8")
            os.utime(f, (1000, 1000))

    def queue_head(self, **extra) -> Path:
        f = self.state / "queue" / f"1-1000-{self.holder.pid}"
        f.write_text(json.dumps({"pid": self.holder.pid, "ctime": self.holder_ctime, "weight": 1, "prio": 1, "cls": SUITE,
                                 **extra}), encoding="utf-8")
        return f

    def waiter(self, cls=SMALL, wait_cap=1.5, **extra):
        _, ctime = self.heavy.proc_identity(os.getpid())
        rec = {"pid": os.getpid(), "ctime": ctime, "weight": 1, "prio": 1, "cls": cls, **extra}
        ok, _ = self.heavy.acquire_token(self.state, rec, wait_cap)
        return ok, rec

    def test_small_waiter_goes_ahead_of_a_suite_capped_head(self) -> None:
        os.environ["NUCLEOS_HEAVY_FAKE_PROBE"] = json.dumps(probe())
        self.hold()
        head = self.queue_head()
        ok, rec = self.waiter(wait_cap=15)
        self.assertTrue(ok)
        self.assertEqual(rec["adm"]["bypass_of"], self.holder.pid)
        mine = json.loads((self.state / "held" / str(os.getpid())).read_text(encoding="utf-8"))
        self.assertEqual(mine["adm"]["bypass_of"], self.holder.pid)
        self.assertTrue(head.exists(), "the head keeps its place")

    def test_head_refused_for_ram_means_no_bypass(self) -> None:
        os.environ["NUCLEOS_HEAVY_FAKE_PROBE"] = json.dumps(probe())
        self.hold()
        head = self.queue_head(pred_mem_mb=35000)  # 40000 free - 35000 < the 6144 floor
        ok, _ = self.waiter(pred_mem_mb=100)
        self.assertFalse(ok)
        self.assertTrue(head.exists())
        self.assertFalse((self.state / "held" / str(os.getpid())).exists())

    def test_suite_waiter_behind_a_suite_capped_head_gets_no_bypass(self) -> None:
        os.environ["NUCLEOS_HEAVY_FAKE_PROBE"] = json.dumps(probe())
        self.hold()
        self.queue_head()
        ok, _ = self.waiter(cls=SUITE)
        self.assertFalse(ok)

    def test_every_non_suite_entry_behind_a_suite_head_is_a_candidate(self) -> None:
        hc = self.heavy._cost_mod()
        order = [(Path(f"1-{i}-{i}"), {"cls": c}) for i, c in enumerate(
            [SUITE, SUITE, SMALL, SMALL], 1)]
        self.assertFalse(self.heavy._bypass_candidate(hc, order, "1-1-1"))
        self.assertFalse(self.heavy._bypass_candidate(hc, order, "1-2-2"))
        self.assertTrue(self.heavy._bypass_candidate(hc, order, "1-3-3"))
        self.assertTrue(self.heavy._bypass_candidate(hc, order, "1-4-4"))
        # A non-suite head is simply the head, not a bypass.
        self.assertFalse(self.heavy._bypass_candidate(hc, order[2:], "1-3-3"))
        # A non-suite head is simply the head: nobody goes ahead of it.
        mixed = [(Path("1-1-1"), {"cls": SMALL}), (Path("1-2-2"), {"cls": SUITE}),
                 (Path("1-3-3"), {"cls": SMALL})]
        self.assertFalse(self.heavy._bypass_candidate(hc, mixed, "1-3-3"))
        self.assertFalse(self.heavy._bypass_candidate(hc, [], "1-3-3"))

    def test_earlier_bypass_waiter_keeps_priority(self) -> None:
        hc = self.heavy._cost_mod()
        held = [(Path(f"h{i}"), {"pid": 1, "weight": 1, "cls": SUITE}) for i in range(4)]
        for _, r in held:
            r["admitted_at"] = 1.0

        def order(first_mem):
            return [(Path("1-1-1"), {"cls": SUITE, "pid": 1}),
                    (Path("1-2-2"), {"cls": SMALL, "pred_mem_mb": first_mem}),
                    (Path("1-3-3"), {"cls": SMALL, "pred_mem_mb": 100})]
        args = (held, probe(), None, 999.0, True)
        # The first small waiter is refused on ram: the second is not held back by it.
        self.assertFalse(self.heavy._earlier_bypass_fits(hc, order(35000), "1-3-3", *args))
        # Both fit: the first goes first, the second waits.
        self.assertTrue(self.heavy._earlier_bypass_fits(hc, order(100), "1-3-3", *args))
        # The first waiter has nobody before it.
        self.assertFalse(self.heavy._earlier_bypass_fits(hc, order(100), "1-2-2", *args))

    def test_bypass_head_reasons(self) -> None:
        hc = self.heavy._cost_mod()
        held = [(Path(f"h{i}"), {"pid": 1, "weight": 1, "cls": SUITE}) for i in range(4)]
        head = [(Path("1-1-77"), {"pid": 77, "weight": 1, "cls": SUITE})]
        pid, why = self.heavy._bypass_head(hc, head, held, probe(), None, 999.0)
        self.assertEqual((pid, why), (77, []))
        # Settle: a recent admission keeps the strict order.
        with mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_SETTLE_S": "20"}):
            pid, why = self.heavy._bypass_head(hc, head, held, probe(), None, 1.0)
        self.assertIsNone(pid)
        self.assertEqual(why, ["settle"])
        # Idle cores.
        pid, why = self.heavy._bypass_head(hc, head, held, probe(busy=32.0), None, 999.0)
        self.assertIsNone(pid)
        self.assertIn("idle", why)
        # A suspended job refuses everything.
        sus = held + [(Path("h9"), {"pid": 1, "weight": 1, "suspended": 5.0})]
        pid, why = self.heavy._bypass_head(hc, head, sus, probe(), None, 999.0)
        self.assertIsNone(pid)
        self.assertEqual(why, ["suspended"])

    def test_wait_why_is_written_to_the_queue_entry_and_keeps_its_mtime(self) -> None:
        os.environ["NUCLEOS_HEAVY_FAKE_PROBE"] = json.dumps(probe())
        self.hold()
        self.queue_head(pred_mem_mb=35000)
        _, ctime = self.heavy.proc_identity(os.getpid())
        qfile = self.state / "queue" / f"1-2000-{os.getpid()}"
        rec = {"pid": os.getpid(), "ctime": ctime, "weight": 1, "prio": 1, "cls": SMALL}
        qfile.write_text(json.dumps(rec), encoding="utf-8")
        os.utime(qfile, (5000, 5000))
        self.assertTrue(self.heavy._note_wait_why(self.state, qfile, rec, ["behind_head", "ram"]))
        self.assertEqual(json.loads(qfile.read_text(encoding="utf-8"))["wait_why"],
                         ["behind_head", "ram"])
        self.assertEqual(int(qfile.stat().st_mtime), 5000)
        self.assertEqual([p.name for p in (self.state / "queue").iterdir()
                          if p.name.startswith(".")], [])
        self.assertFalse(self.heavy._note_wait_why(
            self.state, self.state / "queue" / "gone", rec, ["x"]))

    def test_own_record_update_never_touches_the_drop_tmp(self) -> None:
        _, ctime = self.heavy.proc_identity(os.getpid())
        held = self.state / "held" / str(os.getpid())
        held.write_text(json.dumps({"pid": os.getpid(), "ctime": ctime, "weight": 2}),
                        encoding="utf-8")
        drop_tmp = self.state / f".held-{os.getpid()}.tmp"
        drop_tmp.write_text("{}", encoding="utf-8")
        self.assertTrue(self.heavy._update_own_held(self.state, ctime, {"guarded": True}))
        self.assertTrue(drop_tmp.exists(), "the drop thread's tmp is not the update's")
        self.assertTrue(json.loads(held.read_text(encoding="utf-8"))["guarded"])
        # A Mutex timeout leaves every tmp alone (the update created none).
        with mock.patch.object(self.heavy, "Mutex", side_effect=OSError("busy")):
            self.assertFalse(self.heavy._update_own_held(self.state, ctime, {"x": 1}))
        self.assertTrue(drop_tmp.exists())
        # The sweep still parses the tagged names: a dead pid's goes, a live one's stays.
        dead = subprocess.Popen([sys.executable, "-c", "pass"])
        dead.wait()
        gone = self.state / f".held-{dead.pid}.upd.tmp"
        live = self.state / f".held-{os.getpid()}.why.tmp"
        gone.write_text("{}", encoding="utf-8")
        live.write_text("{}", encoding="utf-8")
        self.heavy._sweep_held_tmp(self.state)
        self.assertFalse(gone.exists())
        self.assertTrue(live.exists())

    def test_suspended_job_refuses_every_admission(self) -> None:
        hc = self.heavy._cost_mod()
        ok, adm = hc.dynamic_fit(1, probe(), 999.0, 12, True, suspended=True)
        self.assertFalse(ok)
        self.assertEqual(adm["why"], ["suspended"])
        self.assertTrue(hc.dynamic_fit(0, probe(), 999.0, 12, True, suspended=True)[0])
        self.assertTrue(hc.any_suspended([(Path("a"), {"suspended": 12.0})]))
        self.assertFalse(hc.any_suspended([{"suspended": None}, {}]))
        # And through the waiter: even a bypass candidate stays queued.
        os.environ["NUCLEOS_HEAVY_FAKE_PROBE"] = json.dumps(probe())
        self.hold(2)
        (self.state / "held" / "hs").write_text(json.dumps(
            {"pid": self.holder.pid, "ctime": self.holder_ctime, "weight": 1, "suspended": 3.0}), encoding="utf-8")
        ok, _ = self.waiter()
        self.assertFalse(ok)


class Decide(unittest.TestCase):
    def setUp(self) -> None:
        self.h = load_heavy()

    @staticmethod
    def rec(pid, at, suspended=None, guarded=True):
        return {"pid": pid, "admitted_at": at, "suspended": suspended, "guarded": guarded}

    def decide(self, me, held, avail, state=None, now=100.0, floor=10000.0):
        return self.h.pressure_decide(me, held, avail, floor, {} if state is None else state, now)

    def test_only_the_newest_running_job_suspends(self) -> None:
        held = [self.rec(1, 1.0), self.rec(2, 2.0), self.rec(3, 3.0)]
        self.assertEqual(self.decide(3, held, 5000), "suspend")
        self.assertEqual(self.decide(2, held, 5000), "")
        self.assertEqual(self.decide(1, held, 5000), "")
        self.assertEqual(self.decide(3, held, 12000), "")  # above the floor: nothing

    def test_one_suspension_per_tick_machine_wide(self) -> None:
        held = [self.rec(1, 1.0), self.rec(2, 2.0), self.rec(3, 3.0, suspended=99.5)]
        self.assertEqual(self.decide(2, held, 5000, now=100.0), "")  # 0.5 s ago: wait
        self.assertEqual(self.decide(2, held, 5000, now=102.0), "suspend")

    def test_the_oldest_job_is_never_frozen(self) -> None:
        held = [self.rec(1, 1.0), self.rec(2, 2.0, suspended=50.0)]
        self.assertEqual(self.decide(1, held, 5000), "")
        self.assertEqual(self.decide(1, [self.rec(1, 1.0)], 5000), "")

    def test_oldest_suspended_resumes_after_two_ticks_above_floor_plus_4gb(self) -> None:
        held = [self.rec(1, 1.0), self.rec(2, 2.0, 50.0), self.rec(3, 3.0, 60.0)]
        s2, s3 = {}, {}
        self.assertEqual(self.decide(2, held, 14500, s2), "")  # first tick
        self.assertEqual(self.decide(2, held, 14500, s2), "resume")
        self.assertEqual(self.decide(3, held, 14500, s3), "")
        self.assertEqual(self.decide(3, held, 14500, s3), "")  # not the oldest
        # Not above floor + 4096 (14096): the count restarts.
        s = {}
        self.assertEqual(self.decide(2, held, 14500, s), "")
        self.assertEqual(self.decide(2, held, 14000, s), "")
        self.assertEqual(self.decide(2, held, 14500, s), "")
        self.assertEqual(self.decide(2, held, 14500, s), "resume")

    def test_critical_for_ten_seconds_kills_the_newest_held_job(self) -> None:
        held = [self.rec(1, 1.0), self.rec(2, 2.0, suspended=50.0)]  # the newest is frozen
        st = {}
        self.assertEqual(self.decide(2, held, 4000, st, now=100.0), "")
        self.assertEqual(self.decide(2, held, 4000, st, now=109.0), "")
        self.assertEqual(self.decide(2, held, 4000, st, now=110.0), "kill")
        st1 = {}
        self.decide(1, held, 4000, st1, now=100.0)
        self.assertEqual(self.decide(1, held, 4000, st1, now=111.0), "")  # not the newest

    def test_critical_timer_restarts_on_recovery_and_on_a_new_newest(self) -> None:
        held = [self.rec(1, 1.0), self.rec(2, 2.0, suspended=50.0)]  # nothing left to freeze
        st = {}
        self.decide(2, held, 4000, st, now=100.0)
        self.decide(2, held, 6000, st, now=105.0)  # above half the floor: reset
        self.assertEqual(self.decide(2, held, 4000, st, now=111.0), "")
        self.assertEqual(self.decide(2, held, 4000, st, now=121.0), "kill")
        # Job 2 is gone: job 1 is newest now and gets its own ten seconds.
        self.assertEqual(self.decide(1, [held[0]], 4000, st, now=122.0), "")
        self.assertEqual(self.decide(1, [held[0]], 4000, st, now=132.0), "kill")


    def test_lone_frozen_job_resumes_whatever_the_ram(self) -> None:
        held = [self.rec(1, 1.0, suspended=90.0), self.rec(2, 2.0, suspended=95.0)]
        self.assertEqual(self.decide(1, held, 5000, now=100.0), "resume")  # oldest, none active
        self.assertEqual(self.decide(2, held, 5000, now=100.0), "")
        # Between floor and floor + 4 GB: still resumes, nothing runs.
        self.assertEqual(self.decide(1, held, 11000, now=100.0), "resume")

    def test_frozen_too_long_resumes_with_ram_else_is_killed(self) -> None:
        held = [self.rec(1, 1.0), self.rec(2, 2.0, suspended=100.0)]
        self.assertEqual(self.decide(2, held, 11000, now=250.0), "")  # 150 s: still waiting
        self.assertEqual(self.decide(2, held, 11000, now=280.0), "resume")  # floor met, 180 s
        self.assertEqual(self.decide(2, held, 7000, now=280.0), "kill")  # under the floor
        self.assertEqual(self.decide(1, held, 7000, now=280.0), "")
        with mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_MAX_FROZEN_S": "30"}):
            self.assertEqual(self.decide(2, held, 11000, now=131.0), "resume")

    def test_unguarded_records_are_never_chosen(self) -> None:
        held = [self.rec(1, 1.0), self.rec(2, 2.0), self.rec(3, 3.0, guarded=False)]
        self.assertEqual(self.decide(3, held, 5000), "")
        self.assertEqual(self.decide(2, held, 5000), "suspend")  # newest guarded one
        # The kill names the newest guarded job, not the newer unguarded one.
        st2, st3 = {}, {}
        self.decide(2, held, 3000, st2, now=100.0)
        self.decide(3, held, 3000, st3, now=100.0)
        self.assertEqual(self.decide(2, held, 3000, st2, now=111.0), "kill")
        self.assertEqual(self.decide(3, held, 3000, st3, now=111.0), "")
        # A frozen unguarded record is not the oldest frozen one.
        held = [self.rec(1, 1.0), self.rec(2, 2.0, suspended=50.0),
                self.rec(3, 0.5, suspended=40.0, guarded=False)]
        self.assertEqual(self.decide(3, held, 20000, {"ok_ticks": 5}), "")


class Guard(unittest.TestCase):
    """PressureGuard with every machine call injected."""

    class Ops:
        def __init__(self):
            self.pids = [10, 11]
            self.calls = []

        def job_pids(self, job):
            return list(self.pids)

        def suspend(self, pid):
            self.calls.append(("suspend", pid))
            return True

        def resume(self, pid):
            self.calls.append(("resume", pid))
            return True

    def setUp(self) -> None:
        self.h = load_heavy()
        self.t = [100.0]
        self.avail = [5000.0]
        self.held = {1: {"pid": 1, "admitted_at": 1.0, "guarded": True},
                     2: {"pid": 2, "admitted_at": 2.0, "guarded": True}}
        self.ops = self.Ops()
        self.killed = []

    def guard(self, me):
        def update(fields):
            self.held[me].update(fields)
            return True

        return self.h.PressureGuard(
            Path("."), object(), None, {}, None, ops=self.ops, me=me,
            read_mem=lambda: {"avail_mb": self.avail[0], "total_mb": 64000},
            read_held=lambda: [dict(r) for r in self.held.values()],
            update_held=update, terminate=lambda: self.killed.append(me),
            clock=lambda: self.t[0], floor=lambda p: 10000.0)

    def test_newest_suspends_marks_its_record_then_resumes_and_clears_it(self) -> None:
        g1, g2 = self.guard(1), self.guard(2)
        self.assertEqual(g1.tick(), "")
        self.assertEqual(g2.tick(), "suspend")
        self.assertEqual(self.ops.calls, [("suspend", 10), ("suspend", 11)])
        self.assertEqual(self.held[2]["suspended"], 100.0)
        self.assertTrue(g2.stats["suspended"])
        self.t[0] += 2
        self.assertEqual(g2.tick(), "")  # frozen already: no second freeze
        self.avail[0] = 20000.0
        self.assertEqual(g2.tick(), "")
        self.t[0] += 2
        self.assertEqual(g2.tick(), "resume")
        self.assertEqual(self.ops.calls[-2:], [("resume", 10), ("resume", 11)])
        self.assertFalse(self.held[2]["suspended"])
        self.assertFalse(g2.stats["suspended"])
        self.assertGreater(g2.stats["suspended_s"], 0)

    def test_critical_kill_flags_the_stats_and_terminates(self) -> None:
        self.avail[0] = 3000.0
        g2 = self.guard(2)
        self.assertEqual(g2.tick(), "suspend")  # below the floor first
        self.t[0] += 10
        self.assertEqual(g2.tick(), "kill")
        self.assertTrue(g2.stats["pressure"])
        self.assertEqual(self.killed, [2])

    def test_a_kill_is_issued_once(self) -> None:
        self.avail[0] = 3000.0
        g2 = self.guard(2)
        g2.tick()
        self.t[0] += 10
        self.assertEqual(g2.tick(), "kill")
        self.t[0] += 2
        with mock.patch.object(self.h.sys, "stderr") as err:
            self.assertEqual(g2.tick(), "")
            self.assertEqual(g2.tick(), "")
        self.assertEqual(self.killed, [2])
        err.write.assert_not_called()

    def test_failing_calls_never_raise(self) -> None:
        g = self.guard(2)
        g.read_mem = lambda: (_ for _ in ()).throw(OSError("probe"))
        self.assertEqual(g.tick(), "")

    def test_kill_switch_and_posix_noop(self) -> None:
        with mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_GUARD": "0"}):
            self.assertFalse(self.h.pressure_guard_enabled())
        with mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_GUARD": "1"}):
            self.assertEqual(self.h.pressure_guard_enabled(), os.name == "nt")


class StallIgnoresSuspended(unittest.TestCase):
    def test_frozen_time_is_not_no_cpu_time(self) -> None:
        h = load_heavy()

        class Proc:
            pid = 1

            def poll(self):
                return None

        killed = []
        stats = {"suspended": True}
        stop = threading.Event()
        with mock.patch.object(h, "_tree_cpu_seconds", lambda pid: 5.0), \
                mock.patch.object(h, "_report_stall", lambda *a: None), \
                mock.patch.object(h, "terminate_tree", lambda *a, **k: killed.append(1)):
            t = threading.Thread(target=h._watch_stall,
                                 args=(Proc(), None, False, stats, 0.8, stop), daemon=True)
            t.start()
            time.sleep(1.6)  # twice the limit, frozen
            self.assertFalse(killed)
            self.assertFalse(stats.get("stalled"))
            stats["suspended"] = False
            t.join(timeout=5)  # now the clock runs and the stall fires
            stop.set()
        self.assertTrue(stats.get("stalled"))
        self.assertEqual(killed, [1])


if __name__ == "__main__":
    unittest.main()
