"""Lane state files, their fail-open reader, the request's tree and the D5 log fields."""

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
import heavy_lane_state as lanes  # noqa: E402


class Base(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        # No detached anomaly tick: it would hold files open in the temp dir.
        env = mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_DIR": str(self.dir),
                                           "NUCLEOS_DEV_ANOMALIES": "0"})
        env.start()
        self.addCleanup(env.stop)
        os.environ.pop("NUCLEOS_TREE_ID", None)
        # The sizing module is another file: these tests pin the defaults without it.
        absent = mock.patch.dict(sys.modules, {"heavy_lane_sizing": None})
        absent.start()
        self.addCleanup(absent.stop)
        lanes._checked.clear()
        heavy._LANE_REQ.clear()

    def read(self, name):
        return json.loads((self.dir / name).read_text(encoding="utf-8"))

    def active(self, ts, waiting=0):
        (self.dir / "lanes_active.json").write_text(json.dumps({
            "v": 1, "ts": ts, "waiting": waiting,
            "trees": [{"id": "T1", "started": ts, "last_request": ts}]}), encoding="utf-8")

    def beat(self, records=None, **kw):
        records = records or {}
        return lanes.beat(self.dir, capacity=lambda: 4,
                          records=lambda sub: records.get(sub, []), **kw)


class ReadActive(Base):
    def test_missing_is_none(self):
        self.assertIsNone(lanes.read_active(self.dir))

    def test_stale_is_none_and_fresh_is_read(self):
        self.active(1000.0)
        self.assertIsNone(lanes.read_active(self.dir, now=1031.0))
        self.assertEqual(lanes.read_active(self.dir, now=1029.0)["trees"][0]["id"], "T1")

    def test_unreadable_or_malformed_is_none(self):
        for text in ("{", "[]", '{"ts": "x", "trees": []}', '{"ts": 1}'):
            (self.dir / "lanes_active.json").write_text(text, encoding="utf-8")
            self.assertIsNone(lanes.read_active(self.dir, now=1.0), text)


class Beat(Base):
    def test_writes_both_files_with_fixed_defaults(self):
        self.assertTrue(self.beat({"queue": [{"tree": "T1", "pid": 1}],
                                   "held": [{"tree": None, "prio": -1, "weight": 2}]},
                                  now=1000.0))
        got = self.read("lanes.json")
        self.assertEqual((got["v"], got["ts"], got["mode"]), (1, 1000.0, "fixed"))
        self.assertEqual((got["capacity"], got["vip_weight"]), (4, 2))
        self.assertEqual((got["lane_weight"], got["lane_count"]), (2, 1))
        self.assertEqual(got["shadow"], {"lane_weight": 2, "lane_count": 1})
        trees = self.read("lane_trees.json")
        self.assertEqual((trees["lend_idle_s"], trees["lane_idle_s"]), (120, 1800))
        self.assertEqual(trees["trees"], {"T1": {"last_request": 1000.0, "busy": True}})

    def test_rewrites_only_when_older_than_heartbeat(self):
        self.assertTrue(self.beat(now=1000.0))
        self.assertFalse(self.beat(now=1004.0))
        self.assertTrue(self.beat(now=1006.0))
        self.assertTrue(self.beat(now=1007.0, force=True))

    def test_idle_tree_keeps_last_request_until_lane_idle(self):
        self.beat({"held": [{"tree": "T1", "pid": 1}]}, now=1000.0)
        self.beat(now=1100.0)
        self.assertEqual(self.read("lane_trees.json")["trees"],
                         {"T1": {"last_request": 1000.0, "busy": False}})
        self.beat(now=1000.0 + 1801)
        self.assertEqual(self.read("lane_trees.json")["trees"], {})

    def test_finished_request_is_not_busy(self):
        self.beat({"held": [{"tree": "T1", "pid": 7}]}, touch="T1", done_pid=7, now=1000.0)
        self.assertEqual(self.read("lane_trees.json")["trees"],
                         {"T1": {"last_request": 1000.0, "busy": False}})


class Probe(Base):
    def test_probe_writes_with_stale_and_missing_active(self):
        for stale in (False, True):
            if stale:
                self.active(time.time() - 100)
            self.assertEqual(heavy.main(["--lanes-probe"]), 0)
            self.assertEqual(self.read("lanes.json")["mode"], "fixed")

    def test_probe_never_fails(self):
        with mock.patch.object(lanes, "sizing", side_effect=RuntimeError("boom")):
            self.assertEqual(heavy.main(["--lanes-probe"]), 0)


class RequestTree(Base):
    def test_leaf_branch_gate_and_final_gate_share_the_tree(self):
        os.environ["NUCLEOS_TREE_ID"] = "T1"
        got = {heavy._request_tree(b) for b in
               ("tree/other-id/leaf", "tree/spec-x-r1/branch", "master", "")}
        self.assertEqual(got, {"T1"})

    def test_branch_name_is_the_fallback(self):
        self.assertEqual(heavy._request_tree("tree/T2/leaf"), "T2")
        self.assertIsNone(heavy._request_tree("master"))


class LogFields(Base):
    def row(self, rec, wait=3.0):
        row = {"wait_queue_s": wait}
        lanes.record_fields(rec, row, 1000, 2000, 3000)
        return row

    def test_defaults(self):
        row = self.row({})
        self.assertEqual((row["t_enq"], row["t_start"], row["t_end"]), (1000, 2000, 3000))
        self.assertEqual((row["tree_lane"], row["tree_class"], row["lent"]), (None, 2, False))
        self.assertEqual((row["lane_wait_s"], row["lend_overrun"]), (None, False))

    def test_from_record_keys(self):
        row = self.row({"tree": "T1", "tree_class": 0, "lent": True, "lend_overrun": True})
        self.assertEqual((row["tree_lane"], row["tree_class"], row["lent"]), ("T1", 0, True))
        self.assertEqual((row["lane_wait_s"], row["lend_overrun"]), (3.0, True))
        self.assertNotIn("lane", row)

    def test_append_log_adds_them_once_per_request(self):
        heavy._LANE_REQ.update(rec={"tree": "T1"}, t_enq=1000)
        heavy.append_log({}, self.dir)
        heavy.append_log({}, self.dir)
        first, second = [json.loads(line) for line in
                         (self.dir / "log.jsonl").read_text(encoding="utf-8").splitlines()]
        self.assertEqual((first["tree_lane"], first["t_start"]), ("T1", None))
        self.assertNotIn("tree_lane", second)


class Status(Base):
    def test_lists_lanes_owners_idleness_and_queue(self):
        self.beat(now=1000.0)
        self.active(1000.0, waiting=3)
        text = "\n".join(lanes.status_lines(self.dir, now=1010.0))
        self.assertIn("2 x weight 2", text)  # capacity 4, no VIP
        self.assertIn("tree T1: idle 10s", text)
        self.assertIn("tree queue: 3 waiting", text)

    def test_says_inactive_without_the_daemon_file(self):
        self.assertIn("inactive", lanes.status_lines(self.dir)[0])


if __name__ == "__main__":
    unittest.main()
