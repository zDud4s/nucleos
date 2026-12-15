import json
import os
import sqlite3
import sys
import tempfile
import unittest
from datetime import datetime, timedelta, timezone

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import context_fit_measure as cfm  # noqa: E402
import devtime_tick_bench as bench  # noqa: E402


class Bench(unittest.TestCase):
    def test_within_limit_is_ok(self):
        r = bench.compare([100, 100, 100], [119, 119, 119], 20.0)
        self.assertTrue(r["ok"])
        self.assertAlmostEqual(r["difference_pct"], 19.0)

    def test_over_limit_fails(self):
        self.assertFalse(bench.compare([100, 100, 100], [121, 121, 121], 20.0)["ok"])

    def test_faster_with_ingestion_is_ok(self):
        self.assertTrue(bench.compare([100], [80], 20.0)["ok"])

    def test_main_exit_codes_from_samples(self):
        with tempfile.TemporaryDirectory() as d:
            a, b, c = (os.path.join(d, n) for n in ("a", "b", "c"))
            with open(a, "w") as f:
                f.write("100\n100\n100\n")
            with open(b, "w") as f:
                f.write("[110, 110, 110]")
            with open(c, "w") as f:
                f.write("150\n150\n")
            self.assertEqual(bench.main(["--samples-without", a, "--samples-with", b]), 0)
            self.assertEqual(bench.main(["--samples-without", a, "--samples-with", c]), 1)
            self.assertEqual(bench.main([]), 2)


class Markdown(unittest.TestCase):
    def test_markdown_block(self):
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "t.db")
            c = sqlite3.connect(path)
            c.execute(
                "CREATE TABLE node_context_fit (node_id TEXT, tree_id TEXT, verdicts TEXT, "
                "evidence TEXT, rules_version INTEGER, computed_at TEXT)"
            )
            ev = json.dumps([{"signal": "u1", "value": 2.0, "threshold": 1.0}])
            c.execute("INSERT INTO node_context_fit VALUES ('a','t1','[]','[]',1,'2026-11-14T00:00:00+00:00')")
            c.execute("INSERT INTO node_context_fit VALUES ('b','t1','[\"under\"]',?,1,'2026-11-14T00:00:00+00:00')", (ev,))
            c.commit()
            c.close()
            start = datetime(2026, 11, 13, tzinfo=timezone.utc)
            # Windows cannot remove the temporary directory while the database is open.
            db = cfm.connect_ro(path)
            try:
                text = cfm.render_markdown(cfm.measure(db, start, start + timedelta(days=7)))
            finally:
                db.close()
            self.assertIn("| fit | 1 | 50.0% |", text)
            self.assertIn("| under | 1 | 50.0% |", text)
            self.assertIn("| u1 | under | 1 |", text)


if __name__ == "__main__":
    unittest.main()
