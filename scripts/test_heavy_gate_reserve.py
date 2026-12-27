#!/usr/bin/env python3
"""Gate reserve in `scripts/heavy.py::_queue_order`: a project holding fewer jobs than its reserve
has that many waiters ordered ahead of every non-reserved one, never ahead of the VIP lane. Pure
ordering tests over a temporary state dir, no broker run."""

from __future__ import annotations

import importlib.util
import json
import os
import shutil
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

# Found by walking up, so the file works from scripts/ and from scripts/heavy_tests/.
HEAVY = next(p / "heavy.py" for p in Path(__file__).resolve().parents if (p / "heavy.py").is_file())
S = 1_000_000_000


def load_heavy():
    spec = importlib.util.spec_from_file_location("heavy_under_test_reserve", HEAVY)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class GateReserveTests(unittest.TestCase):
    def setUp(self) -> None:
        self.heavy = load_heavy()
        self.tmp = Path(tempfile.mkdtemp(prefix="heavy-reserve-"))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        (self.tmp / "held").mkdir()
        self.now = time.time_ns()

    def entry(self, prio: int, waited_s: float, pid: int, project: str = "", reserve=None):
        rec = {"prio": prio, "pid": pid}
        if project:
            rec.update(project=project, reserve=reserve)
        tag = self.heavy._prio_tag(prio)
        return (self.tmp / f"{tag}-{self.now - int(waited_s * S)}-{pid}", rec)

    def hold(self, project: str) -> None:
        # Held records are named by a live pid; this process is one.
        rec = {"pid": os.getpid(), "weight": 1, "project": project, "reserve": 1}
        (self.tmp / "held" / str(os.getpid())).write_text(json.dumps(rec), encoding="utf-8")

    def order(self, *items) -> list[int]:
        out = self.heavy._queue_order(list(items), self.tmp)
        return [int(p.name.rsplit("-", 1)[1]) for p, _ in out]

    def test_reserved_waiter_overtakes_earlier_and_higher_priority(self) -> None:
        early = self.entry(0, 100, 1)
        mine = self.entry(1, 10, 2, "p", 1)
        self.assertEqual(self.order(early, mine), [2, 1])

    def test_only_the_oldest_up_to_the_reserve_overtake(self) -> None:
        other = self.entry(1, 100, 1)
        first = self.entry(1, 50, 2, "p", 2)
        second = self.entry(1, 40, 3, "p", 2)
        third = self.entry(1, 30, 4, "p", 2)
        self.assertEqual(self.order(third, second, first, other), [2, 3, 1, 4])

    def test_held_jobs_count_against_the_reserve(self) -> None:
        self.hold("p")
        other = self.entry(1, 100, 1)
        mine = self.entry(1, 10, 2, "p", 1)
        self.assertEqual(self.order(mine, other), [1, 2])

    def test_another_projects_held_jobs_do_not_count(self) -> None:
        self.hold("q")
        other = self.entry(1, 100, 1)
        mine = self.entry(1, 10, 2, "p", 1)
        self.assertEqual(self.order(other, mine), [2, 1])

    def test_never_ahead_of_the_vip_lane(self) -> None:
        vip = self.entry(-1, 1, 1)
        mine = self.entry(1, 100, 2, "p", 1)
        self.assertEqual(self.order(mine, vip), [1, 2])

    def test_no_or_bad_reserve_keeps_the_order(self) -> None:
        for bad in (None, "", "x", 0, -2):
            with self.subTest(reserve=bad):
                other = self.entry(1, 100, 1)
                mine = self.entry(1, 10, 2, "p", bad)
                self.assertEqual(self.order(mine, other), [1, 2])

    def test_record_fields_from_the_environment(self) -> None:
        def fields(**env) -> dict:
            with mock.patch.dict(os.environ, env):
                for name in ("NUCLEOS_HEAVY_PROJECT", "NUCLEOS_HEAVY_RESERVE"):
                    if name not in env:
                        os.environ.pop(name, None)
                return self.heavy._gate_reserve()

        self.assertEqual(fields(NUCLEOS_HEAVY_PROJECT="p", NUCLEOS_HEAVY_RESERVE="5"),
                         {"project": "p", "reserve": 5})
        self.assertEqual(fields(), {})
        self.assertEqual(fields(NUCLEOS_HEAVY_PROJECT="p"), {})
        self.assertEqual(fields(NUCLEOS_HEAVY_RESERVE="2"), {})
        for bad in ("", "x", "0", "-1"):
            self.assertEqual(fields(NUCLEOS_HEAVY_PROJECT="p", NUCLEOS_HEAVY_RESERVE=bad), {})


if __name__ == "__main__":
    unittest.main()
