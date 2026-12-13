import json
import os
import sqlite3
import sys
import tempfile
import unittest
from datetime import datetime, timedelta, timezone

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import context_fit_measure as cfm  # noqa: E402

START = datetime(2026, 11, 13, tzinfo=timezone.utc)
END = START + timedelta(days=7)


def make_db(path):
    c = sqlite3.connect(path)
    c.execute(
        "CREATE TABLE node_context_fit (node_id TEXT PRIMARY KEY, tree_id TEXT, layer TEXT, "
        "verdicts TEXT DEFAULT '[]', evidence TEXT DEFAULT '[]', given TEXT DEFAULT '{}', "
        "used TEXT DEFAULT '{}', rules_version INTEGER, computed_at TEXT)"
    )
    ev = lambda s, v, t: {"signal": s, "value": v, "threshold": t}
    rows = [
        ("a", "t1", [], [], 1, "2026-11-13T00:00:00+00:00"),
        ("b", "t1", ["under"], [ev("u1", 2.0, 1.0)], 1, "2026-11-14T10:00:00+00:00"),
        ("c", "t2", ["under", "split"], [ev("u1", 4.0, 1.0), ev("s2", 3.0, 2.0)], 2, "2026-11-15T10:00:00+00:00"),
        ("d", "t2", ["over"], [ev("o3", 9.0, 5.0)], 2, "2026-11-19T23:59:59+00:00"),
        ("early", "t0", ["over"], [ev("o3", 1.0, 1.0)], 1, "2026-11-12T23:59:59+00:00"),
        ("late", "t9", [], [], 1, "2026-11-20T00:00:00+00:00"),
    ]
    for n, t, v, e, r, at in rows:
        c.execute(
            "INSERT INTO node_context_fit (node_id, tree_id, layer, verdicts, evidence, rules_version, computed_at) "
            "VALUES (?,?,?,?,?,?,?)",
            (n, t, "core", json.dumps(v), json.dumps(e), r, at),
        )
    c.commit()
    c.close()


class Measure(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.db = os.path.join(self.dir.name, "t.db")
        make_db(self.db)

    def tearDown(self):
        self.dir.cleanup()

    def test_window_counts_and_fractions(self):
        r = cfm.measure(cfm.connect_ro(self.db), START, END)
        self.assertEqual(r["nodes"], 4)
        v = r["verdicts"]
        self.assertEqual([v[k]["nodes"] for k in ("fit", "under", "over", "split")], [1, 2, 1, 1])
        self.assertEqual(v["under"]["fraction"], 0.5)
        self.assertEqual((r["trees"], r["tree_ids"]), (2, ["t1", "t2"]))
        self.assertEqual(r["rules_versions"], {"1": 2, "2": 2})

    def test_evidence_per_signal(self):
        e = cfm.measure(cfm.connect_ro(self.db), START, END)["evidence"]
        self.assertEqual(e["u1"]["cards"], 2)
        self.assertEqual((e["u1"]["value_min"], e["u1"]["value_median"], e["u1"]["value_max"]), (2.0, 3.0, 4.0))
        self.assertEqual(e["s2"]["verdict"], "split")

    def test_empty_window_has_no_fractions(self):
        r = cfm.measure(cfm.connect_ro(self.db), START - timedelta(days=100), START - timedelta(days=90))
        self.assertEqual(r["nodes"], 0)
        self.assertIsNone(r["verdicts"]["fit"]["fraction"])

    def test_connection_is_read_only(self):
        with self.assertRaises(sqlite3.OperationalError):
            cfm.connect_ro(self.db).execute("DELETE FROM node_context_fit")

    def test_main_hides_tree_ids_by_default(self):
        import contextlib
        import io

        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.assertEqual(cfm.main(["--db", self.db, "--json"]), 0)
        self.assertEqual(json.loads(out.getvalue())["tree_ids"], [])


if __name__ == "__main__":
    unittest.main()
