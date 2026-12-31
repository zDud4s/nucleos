#!/usr/bin/env python3
"""Admission-queue aging in `scripts/heavy.py::_queue_order`: every NUCLEOS_HEAVY_QUEUE_AGE_S
spent waiting lifts an entry one priority level (never below 0), so a prio-1 entry is not
starved for ever by a steady stream of prio-0 arrivals. Pure ordering tests, no broker run."""

from __future__ import annotations

import importlib.util
import json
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


class TreeAgeTests(QueueAgingTests):
    def entry(self, prio: int, waited_s: float, pid: int, **rec):
        arrival = self.now - int(waited_s * S)
        return (self.tmp / f"{prio}-{arrival}-{pid}", {"prio": prio, "pid": pid, **rec})

    def test_older_tree_beats_younger_trees_earlier_request(self) -> None:
        self.heavy._queue_order([self.entry(1, 300, 9, tree="old")], self.tmp)  # seen 300 s ago
        young = self.entry(1, 100, 1, tree="young")  # arrived before old's second request
        old = self.entry(1, 50, 2, tree="old")
        self.assertEqual(self.order(young, old), [2, 1])
        self.assertTrue((self.tmp / "tree_seen.json").is_file())  # first-seen is persisted

    def test_feature_branch_gate_ahead_of_leaf_gate(self) -> None:
        leaf = self.entry(1, 100, 1, tree="t1", branch="tree/t1/leaf")
        final = self.entry(1, 10, 2, tree="t2", branch="spec/x")
        self.assertEqual(self.order(leaf, final), [2, 1])

    def test_branch_tree_id(self) -> None:
        self.assertEqual(self.heavy._branch_tree_id("tree/abc/leaf-1"), "abc")
        self.assertIsNone(self.heavy._branch_tree_id("spec/abc"))


HOUR = 3600


class FinishFirstTests(TreeAgeTests):
    """A backlog where every waiter is hours old: the tree nearest to closing goes first, and
    the bounded overtake count keeps the oldest waiter from starving."""

    def rank(self, **trees) -> None:
        """tree=(open_branches, active_since_ms)"""
        doc = {"written_ms": 1, "trees": {
            t: {"open_branches": n, "active_since_ms": since} for t, (n, since) in trees.items()}}
        (self.tmp / "tree_rank.json").write_text(json.dumps(doc), encoding="utf-8")

    def gate(self, tree: str, hours: float, pid: int, **rec):
        rec.setdefault("branch", f"tree/{tree}/leaf{pid}")
        return self.entry(1, hours * HOUR, pid, tree=tree, **rec)

    def backlog(self) -> list:
        return [self.gate("wide", 5, 1), self.gate("mid", 4, 2), self.gate("near", 3, 3)]

    def admit(self, queue: list) -> int:
        order = self.heavy._queue_order(queue, self.tmp)
        self.heavy._note_admission(self.tmp, order, order[0][0].name)
        queue.remove(order[0])
        return order[0][1]["pid"]

    def test_fewest_open_branches_first_however_old_the_backlog(self) -> None:
        self.rank(wide=(5, 10), mid=(3, 10), near=(1, 10))
        self.assertEqual(self.order(*self.backlog()), [3, 2, 1])

    def test_equal_open_branches_oldest_active_tree_first(self) -> None:
        self.rank(wide=(2, 30), mid=(2, 10), near=(2, 20))
        self.assertEqual(self.order(*self.backlog()), [2, 3, 1])

    def test_no_rank_file_orders_by_tree_first_seen(self) -> None:
        self.assertEqual(self.order(*self.backlog()), [1, 2, 3])
        (self.tmp / "tree_seen.json").write_text(
            json.dumps({"near": 1, "mid": 2, "wide": 3}), encoding="utf-8")
        self.assertEqual(self.order(*self.backlog()), [3, 2, 1])

    def test_malformed_rank_file_is_ignored(self) -> None:
        for bad in ("", "{", "[]", "null", '{"trees": []}', '{"trees": {"near": 3}}',
                    '{"trees": {"near": {"open_branches": -1, "active_since_ms": 1}}}',
                    '{"trees": {"near": {"open_branches": "x", "active_since_ms": 1}}}',
                    '{"trees": {"near": {"open_branches": 0}}}'):
            with self.subTest(bad=bad):
                (self.tmp / "tree_rank.json").write_text(bad, encoding="utf-8")
                self.assertEqual(self.order(*self.backlog()), [1, 2, 3])

    def test_unlisted_tree_follows_the_listed_ones(self) -> None:
        self.rank(near=(9, 10))
        self.assertEqual(self.order(*self.backlog()), [3, 1, 2])

    def test_root_and_feature_gates_take_their_trees_rank(self) -> None:
        self.rank(**{"wip-2026-12-29": (1, 10), "other": (0, 10)})
        leaf = self.gate("wip-2026-12-29", 5, 1)
        root = self.gate("wip-2026-12-29", 1, 2, branch="tree/wip-2026-12-29/root")
        feat = self.entry(1, HOUR, 3, branch="feat/wip")
        other = self.gate("other", 1, 4)
        self.assertEqual(self.order(leaf, root, feat, other), [4, 2, 3, 1])

    def test_run_branch_is_not_a_closing_gate(self) -> None:
        self.rank(near=(1, 10))
        run = self.entry(1, 5 * HOUR, 1, branch="nucleos/run-7")
        self.assertEqual(self.order(run, self.gate("near", 1, 2)), [2, 1])

    def test_oldest_waiter_is_passed_a_bounded_number_of_times(self) -> None:
        self.rank(wide=(5, 10), near=(1, 10))
        queue = [self.gate("wide", 9, 1)]
        queue += [self.gate("near", 8 - i * 0.1, 10 + i) for i in range(8)]
        served = [self.admit(queue) for _ in range(5)]
        self.assertEqual(served.index(1), self.heavy.OVERTAKE_MAX)

    def test_backlog_does_not_collapse_to_arrival_order(self) -> None:
        self.rank(wide=(5, 10), near=(1, 10))
        queue = [self.gate("wide", 9 - i * 0.1, 1 + i) for i in range(6)]
        queue += [self.gate("near", 5 - i * 0.1, 10 + i) for i in range(12)]
        served = [self.admit(queue) for _ in range(12)]
        self.assertEqual(served, [10, 11, 12, 1, 13, 14, 15, 2, 16, 17, 18, 3])

    def test_reading_the_order_advances_no_count(self) -> None:
        self.rank(wide=(5, 10), near=(1, 10))
        queue = [self.gate("wide", 9, 1), self.gate("near", 8, 2)]
        for _ in range(10):
            self.assertEqual(self.order(*queue), [2, 1])
        self.assertFalse((self.tmp / "overtaken.json").exists())

    def test_small_jobs_do_not_count_against_a_waiting_suite(self) -> None:
        suite = "cargo|nextest|nucleos-base+nucleos-core|a|c"
        self.rank(wide=(5, 10), near=(1, 10))
        queue = [self.gate("wide", 9, 1, cls=suite)]
        queue += [self.gate("near", 8 - i * 0.1, 10 + i) for i in range(6)]
        for _ in range(6):
            self.admit(queue)
        queue.append(self.gate("near", 1, 20, cls=suite))
        self.assertEqual(self.order(*queue), [20, 1])


if __name__ == "__main__":
    unittest.main()
