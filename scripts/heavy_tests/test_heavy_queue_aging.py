#!/usr/bin/env python3
"""Admission-queue aging in `scripts/heavy.py::_queue_order`: every NUCLEOS_HEAVY_QUEUE_AGE_S
spent waiting lifts an entry one priority level (never below 0), so a prio-1 entry is not
starved for ever by a steady stream of prio-0 arrivals. Pure ordering tests, no broker run."""

from __future__ import annotations

import importlib.util
import os
import tempfile
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
HEAVY = ROOT / "scripts" / "heavy.py"
S = 1_000_000_000


def load_heavy():
    spec = importlib.util.spec_from_file_location("heavy_under_test_aging", HEAVY)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class QueueAgingTests(unittest.TestCase):
    def setUp(self) -> None:
        self.heavy = load_heavy()
        self.tmp = Path(tempfile.mkdtemp(prefix="heavy-qage-"))
        self.now = time.time_ns()
        self._saved = os.environ.get("NUCLEOS_HEAVY_QUEUE_AGE_S")
        os.environ["NUCLEOS_HEAVY_QUEUE_AGE_S"] = "600"

    def tearDown(self) -> None:
        if self._saved is None:
            os.environ.pop("NUCLEOS_HEAVY_QUEUE_AGE_S", None)
        else:
            os.environ["NUCLEOS_HEAVY_QUEUE_AGE_S"] = self._saved

    def entry(self, prio: int, waited_s: float, pid: int):
        arrival = self.now - int(waited_s * S)
        return (self.tmp / f"{prio}-{arrival}-{pid}", {"prio": prio, "pid": pid})

    def order(self, *items) -> list[int]:
        out = self.heavy._queue_order(list(items), self.tmp)
        return [int(p.name.rsplit("-", 1)[1]) for p, _ in out]

    def test_old_prio1_beats_fresh_prio0(self) -> None:
        old1 = self.entry(1, 1800, 1)
        new0 = self.entry(0, 0, 2)
        self.assertEqual(self.order(new0, old1), [1, 2])

    def test_young_prio1_stays_behind(self) -> None:
        young1 = self.entry(1, 100, 1)
        new0 = self.entry(0, 0, 2)
        self.assertEqual(self.order(young1, new0), [2, 1])

    def test_aging_off_keeps_raw_order(self) -> None:
        os.environ["NUCLEOS_HEAVY_QUEUE_AGE_S"] = "0"
        old1 = self.entry(1, 100000, 1)
        new0 = self.entry(0, 0, 2)
        self.assertEqual(self.order(old1, new0), [2, 1])

    def test_equal_aged_prio_is_fifo(self) -> None:
        # prio 1 aged one level equals prio 0: the older arrival goes first.
        a = self.entry(1, 700, 1)   # ages to 0, arrived earlier
        b = self.entry(0, 50, 2)
        c = self.entry(0, 10, 3)
        self.assertEqual(self.order(c, b, a), [1, 2, 3])


if __name__ == "__main__":
    unittest.main()
