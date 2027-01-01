"""No lane starvation: a head the reservations refuse does not block the queue, and an idle owner's
reservation is lent to class 2 and comes back without preemption. Same simulated broker as
test_heavy_lane_admit: state files in a temp dir, no child process, no sleeping."""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from test_heavy_lane_admit import Base, rec  # noqa: E402


class HeadOfLine(Base):
    def setUp(self):
        super().setUp()
        # The 2026-12-31 state: two lanes of 2 at capacity 4, A runs a job of 2, B is idle.
        self.active({"A": 0, "B": 96}, waiting=1)
        self.held = [rec("A", weight=2)]
        self.hold(self.held[0])

    def test_a_lane_refused_head_lets_class_two_run(self):
        head = self.entry(rec("A", cls="long", name="over"), 5000)
        gate = self.entry(rec(weight=2, cls="long", name="gate"), 100)
        self.assertEqual(self.order(head, gate), ["gate", "over"])
        view = self.lanes(held=self.held, queued=[head[1], gate[1]])
        self.assertFalse(view.check(head[1])["ok"])
        self.assertTrue(view.admit(gate[1])[0])
        self.assertEqual((gate[1]["tree_class"], gate[1]["lent_from"]), (2, ["B"]))

    def test_the_gate_reserve_does_not_promote_a_lane_refused_waiter(self):
        head = self.entry(rec("A", cls="long", name="over", project="p", reserve=1), 5000)
        gate = self.entry(rec(weight=2, cls="long", name="gate"), 100)
        self.assertEqual(self.order(head, gate), ["gate", "over"])

    def test_a_head_refused_by_capacity_keeps_its_place(self):
        head = self.entry(rec("A", weight=3, name="big"), 50)
        small = self.entry(rec(name="small"), 100)  # admissible, and older
        self.assertEqual(self.order(head, small), ["big", "small"])


class Reclaim(Base):
    def test_lent_reservation_returns_to_its_owner(self):
        self.active({"A": 0, "B": 5}, waiting=1)
        first = rec("A", weight=2)
        gate = rec(weight=2, cls="long")
        view = self.lanes(held=[first], queued=[gate])
        self.assertTrue(view.admit(gate)[0])
        self.assertEqual((gate["lent"], gate["lent_from"]), (True, ["B"]))

        # B asks: nothing is killed, and B is ahead of every class 1 and 2 waiter.
        self.hold(first)
        self.hold(gate)
        owner = self.entry(rec("B", weight=2, name="owner"))
        stranger = self.entry(rec(name="stranger"), 3000)
        over = self.entry(rec("A", name="over"), 4000)
        self.assertEqual(self.order(stranger, over, owner)[0], "owner")
        queued = [owner[1], stranger[1], over[1]]
        full = self.lanes(held=[first, gate], queued=queued)
        self.assertFalse(full.check(owner[1])["ok"])
        self.assertEqual(len(full.held), 2)

        # The next freed slot is the owner's: only it passes the lane rule.
        freed = self.lanes(held=[first], queued=queued)
        self.assertTrue(freed.check(owner[1])["ok"])
        for other in (stranger, over):
            self.assertFalse(freed.check(other[1])["ok"], other[1]["name"])


if __name__ == "__main__":
    unittest.main()
