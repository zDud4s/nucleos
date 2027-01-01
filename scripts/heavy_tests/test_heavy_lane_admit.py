"""Admission by tree lanes (D4, D6, D8-D10) against a simulated broker: state files in a temp dir,
records as dicts, no child process."""

from __future__ import annotations

import json
import os
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import heavy  # noqa: E402
import heavy_cost  # noqa: E402
import heavy_lane_admit as admit  # noqa: E402

SUITE = "cargo|nextest|ws|a|x"


def rec(tree=None, weight=1, cls="short", prio=1, **extra):
    return {"tree": tree, "weight": weight, "cls": cls, "prio": prio, **extra}


class Base(unittest.TestCase):
    LANE_WEIGHT = 2  # None: no lanes.json, so the configured TREE_LANE_WEIGHT

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        env = mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_DIR": str(self.dir),
                                           "NUCLEOS_DEV_ANOMALIES": "0",
                                           "NUCLEOS_HEAVY_CAPACITY": "4"})
        env.start()
        self.addCleanup(env.stop)
        os.environ.pop("NUCLEOS_TREE_ID", None)
        os.environ.pop("NUCLEOS_HEAVY_SETTLE_S", None)
        os.environ.pop("NUCLEOS_HEAVY_QUEUE_AGE_S", None)
        os.environ.pop("NUCLEOS_HEAVY_BATCH_MAX", None)
        self.pid = 100000
        rows = []
        for cls, seconds, count in (("short", 10, 20), ("long", 400, 20), ("few", 10, 19)):
            rows += [json.dumps({"cls": cls, "t_start": 0, "t_end": seconds * 1000})] * count
        (self.dir / "log.jsonl").write_text("\n".join(rows) + "\n", encoding="utf-8")
        if self.LANE_WEIGHT:
            (self.dir / "lanes.json").write_text(json.dumps({"lane_weight": self.LANE_WEIGHT}),
                                                 encoding="utf-8")

    def active(self, idle: dict, waiting=0, ts=None):
        """lanes_active.json: {tree id: seconds since its last request}."""
        now = time.time()
        trees = [{"id": t, "started": now - s, "last_request": now - s} for t, s in idle.items()]
        (self.dir / "lanes_active.json").write_text(json.dumps(
            {"v": 1, "ts": now if ts is None else ts, "waiting": waiting, "trees": trees}),
            encoding="utf-8")

    def lanes(self, held=(), queued=(), capacity=4):
        view = admit.load(self.dir, list(held), list(queued), capacity)
        self.assertIsNotNone(view)
        return view

    def entry(self, record, age_s=0.0):
        """A queue (path, record) pair, written to disk, `age_s` seconds old."""
        self.pid += 1
        ns = time.time_ns() - int(age_s * 1e9)
        tag = "v" if record["prio"] == -1 else str(record["prio"])
        path = self.dir / "queue" / f"{tag}-{ns}-{self.pid}"
        record["pid"] = self.pid
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(record), encoding="utf-8")
        return path, record

    def hold(self, record):
        self.pid += 1
        path = self.dir / "held" / str(self.pid)
        path.parent.mkdir(parents=True, exist_ok=True)
        # A live pid: the broker's readers skip the records of dead processes.
        path.write_text(json.dumps(dict(record, pid=os.getpid())), encoding="utf-8")

    def order(self, *entries):
        return [r["name"] for _, r in heavy._queue_order(list(entries), self.dir)]


class Order(Base):
    def setUp(self):
        super().setUp()
        os.environ["NUCLEOS_HEAVY_CAPACITY"] = "8"
        self.active({"A": 0, "B": 0}, waiting=1)
        self.hold(rec("A", weight=2))

    def test_class_order_zero_one_two(self):
        got = self.order(self.entry(rec(name="none"), 3), self.entry(rec("A", name="over"), 2),
                         self.entry(rec("B", name="owner"), 1))
        self.assertEqual(got, ["owner", "over", "none"])

    def test_vip_is_above_every_class(self):
        got = self.order(self.entry(rec("B", name="owner"), 5),
                         self.entry(rec(prio=-1, name="vip")))
        self.assertEqual(got, ["vip", "owner"])

    def test_aged_class_two_never_passes_class_zero(self):
        got = self.order(self.entry(rec(prio=2, name="old"), 100000),
                         self.entry(rec("B", prio=2, name="owner")))
        self.assertEqual(got, ["owner", "old"])

    def test_vip_is_never_limited(self):
        view = self.lanes(held=[rec("A", weight=4)], capacity=4)
        self.assertTrue(view.check(rec(prio=-1, weight=4))["ok"])


class Capacity(Base):
    def test_one_tree_with_four_leaves_uses_all_capacity(self):
        self.active({"A": 0})
        view = self.lanes(capacity=8)
        for _ in range(4):
            leaf = rec("A", weight=2)
            self.assertTrue(view.admit(leaf)[0])
            self.assertEqual(leaf["tree_class"], 0)
            view.add_held(leaf)

    def test_second_suite_of_a_tree_runs_when_nobody_waits(self):
        self.active({"A": 0})
        second = rec("A", cls=SUITE)
        view = self.lanes(held=[rec("A", cls=SUITE)])
        self.assertEqual(view.classify(second), 0)
        self.assertEqual(view.suites_held(second, 1), 0)
        self.active({"A": 0}, waiting=1)
        view = self.lanes(held=[rec("A", cls=SUITE)])
        self.assertEqual(view.classify(second), 1)
        self.assertEqual(view.suites_held(second, 1), 1)

    def test_a_waiting_tree_ends_expansion_and_evicts_nothing(self):
        held = [rec("A", weight=2)]
        self.active({"A": 0})
        self.assertEqual(self.lanes(held=held, capacity=8).classify(rec("A", weight=2)), 0)
        self.active({"A": 0}, waiting=1)
        view = self.lanes(held=held, capacity=8)
        self.assertEqual(view.classify(rec("A", weight=2)), 1)
        self.assertEqual(view.held, held)

    def test_capacity_drop_refuses_new_work_and_keeps_what_runs(self):
        held = [rec("A", weight=3)]
        self.active({"A": 0})
        view = self.lanes(held=held, capacity=2)
        self.assertFalse(view.check(rec("A"))["ok"])
        self.assertEqual(view.held, held)

    def test_tiny_capacity_still_admits_when_nothing_is_held(self):
        self.active({"A": 0, "B": 0}, waiting=1)
        view = self.lanes(capacity=1)
        self.assertEqual((view.lane_count, view.lane_weight), (1, 1))
        self.assertTrue(view.check(rec("A"))["ok"])


class NarrowLanes(Base):
    """The configured lanes: four of one unit at capacity 4."""

    LANE_WEIGHT = None
    TREES = {"A": 0, "B": 0, "C": 0, "D": 0}

    def test_capacity_4_has_four_lanes(self):
        self.active(self.TREES)
        view = self.lanes()
        self.assertEqual((view.lane_count, view.lane_weight), (4, 1))
        self.assertEqual(len(view.owners), 4)

    def test_queued_ordinary_jobs_run_while_capacity_allows(self):
        self.active(self.TREES, waiting=1)
        queued = [rec(t, weight=2, cls="long") for t in self.TREES]
        view = self.lanes(queued=queued)
        for request in queued[:2]:
            self.assertTrue(view.admit(request)[0])
            self.assertEqual(request["tree_class"], 0)
            view.add_held(request)
        self.assertFalse(view.check(queued[2])["ok"])  # capacity, not the reservations

    def test_a_second_job_of_a_tree_leaves_the_other_lanes_free(self):
        self.active(self.TREES, waiting=1)
        view = self.lanes(held=[rec("A", weight=1)])
        self.assertEqual(view.classify(rec("A", weight=1)), 1)
        self.assertFalse(view.check(rec("A", weight=1, cls="long"))["ok"])

    def test_a_job_above_the_ordinary_weight_gets_no_floor(self):
        self.active(self.TREES, waiting=1)
        self.assertEqual(self.lanes().classify(rec("A", weight=3)), 1)


class Lending(Base):
    def ask(self, idle_a, cls="short", queued=()):
        """B holds its whole lane and asks for one more while A's lane is unused."""
        self.active({"A": idle_a, "B": 0}, waiting=1)
        view = self.lanes(held=[rec("B", weight=2)], queued=queued)
        return view.check(rec("B", cls=cls))

    def test_nothing_is_lent_before_lend_idle_s(self):
        self.assertFalse(self.ask(60)["ok"])

    def test_an_idle_lane_is_lent_to_a_short_class(self):
        got = self.ask(130)
        self.assertEqual((got["ok"], got["lent"], got["lent_from"]), (True, True, ["A"]))

    def test_long_or_unsampled_classes_borrow_nothing(self):
        for cls in ("long", "few", "never-seen"):
            self.assertFalse(self.ask(130, cls=cls)["ok"], cls)

    def test_an_owner_with_a_queued_request_lends_nothing(self):
        self.assertFalse(self.ask(130, queued=[rec("A")])["ok"])

    def test_returning_owner_goes_ahead_without_killing_the_lent_job(self):
        self.active({"A": 130, "B": 0}, waiting=1)
        borrowed = rec("B", weight=2, lent=True, lent_from=["A"])
        self.hold(rec("B", weight=2))
        self.hold(borrowed)
        owner = rec("A", weight=2, name="owner")
        got = self.order(self.entry(rec("B", name="more"), 50), self.entry(owner))
        self.assertEqual(got, ["owner", "more"])
        view = self.lanes(held=[rec("B", weight=2), borrowed], queued=[owner])
        self.assertFalse(view.check(owner)["ok"])  # nothing is killed: it takes the next freed
        self.assertEqual(len(view.held), 2)
        self.assertTrue(self.lanes(held=[rec("B", weight=2)], queued=[owner]).check(owner)["ok"])

    def test_an_owner_delayed_past_the_limit_is_counted(self):
        now = time.time()
        lent = rec("B", lent=True, lent_from=["A"])
        admit.finish(self.dir, lent, int((now - 400) * 1000), int(now * 1000),
                     [rec("A", t_enq=now - 300)])
        self.assertTrue(lent["lend_overrun"])
        self.assertEqual(admit.status_line(self.dir), "lend violations: 1")

    def test_a_short_wait_behind_a_lent_job_is_no_violation(self):
        now = time.time()
        lent = rec("B", lent=True, lent_from=["A"])
        admit.finish(self.dir, lent, int((now - 20) * 1000), int(now * 1000),
                     [rec("A", t_enq=now - 10)])
        self.assertFalse(lent["lend_overrun"])
        self.assertEqual(admit.violations(self.dir), 0)


class Reservation(Base):
    def ask(self, idle: dict, record: dict) -> dict:
        self.active(idle, waiting=1)
        return self.lanes(held=[rec("B", weight=2)]).check(record)

    def test_absent_tree_frees_its_lane_and_idle_tree_keeps_it_until_lane_idle_s(self):
        for idle in (60, 1700):  # still A's lane: refused to class 1, only lent to class 2
            trees = {"A": idle, "B": 0}
            self.assertFalse(self.ask(trees, rec("B", weight=2, cls="long"))["ok"], idle)
            got = self.ask(trees, rec(weight=2, cls="long"))
            self.assertEqual((got["ok"], got["lent_from"]), (True, ["A"]), idle)
        for trees in ({"A": 1801, "B": 0}, {"B": 0}):
            got = self.ask(trees, rec(weight=2, cls="long"))
            self.assertEqual((got["ok"], got["lent"]), (True, False))

    def test_an_owner_holding_part_of_its_lane_lends_nothing(self):
        self.active({"A": 0, "B": 0}, waiting=1)
        view = self.lanes(held=[rec("B", weight=2), rec("A", weight=1)])
        got = view.check(rec(weight=1, cls="short"))
        self.assertEqual((got["ok"], got["reserved"]), (False, True))

    def test_a_tree_that_lost_its_lane_heads_class_two(self):
        self.active({"A": 1801}, waiting=1)
        back = rec("A", name="back")
        admit.mark_request(self.dir, back, [])
        self.assertTrue(back["lane_lost"])
        got = self.order(self.entry(rec(name="stranger"), 30), self.entry(back))
        self.assertEqual(got, ["back", "stranger"])

    def test_batch_followers_respect_the_reservation(self):
        self.active({"A": 0, "B": 0}, waiting=1)
        head = rec("A", weight=2)
        for tree, granted in (("A", 0), ("B", 1)):
            view = self.lanes(held=[head])
            order = [self.entry(dict(head)), self.entry(rec(tree, weight=2, cls="long"))]
            (self.dir / "held").mkdir(exist_ok=True)
            got = heavy._grant_followers(heavy_cost, self.dir, order, 1, 2, False, None, None,
                                         None, view)
            self.assertEqual(got, granted, tree)
        written = json.loads((self.dir / "held" / str(order[1][1]["pid"])).read_text("utf-8"))
        self.assertEqual(written["tree_class"], 0)


class FailOpen(Base):
    def test_missing_stale_or_garbled_active_file_means_no_lanes(self):
        self.assertIsNone(admit.load(self.dir, [], [], 4))
        self.active({"A": 0}, ts=time.time() - 60)
        self.assertIsNone(admit.load(self.dir, [], [], 4))
        (self.dir / "lanes_active.json").write_text("{", encoding="utf-8")
        self.assertIsNone(admit.load(self.dir, [], [], 4))

    def test_without_lanes_the_queue_is_ordered_as_before(self):
        got = self.order(self.entry(rec("A", name="second"), 1),
                         self.entry(rec(name="first"), 2))
        self.assertEqual(got, ["first", "second"])


if __name__ == "__main__":
    unittest.main()
