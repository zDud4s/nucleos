#!/usr/bin/env python3
"""scripts/db_measure.py on a tiny schema in a temporary file: the report and the live-path refusal.

Hermetic: the database is built in a TemporaryDirectory with the view definitions of migration 0270;
`NUCLEOS_DATA_DIR` is pointed at a temporary directory so the "live" database is a fake one.
"""

import os
import sqlite3
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import db_measure  # noqa: E402

SCHEMA = """
CREATE TABLE runs (id INTEGER PRIMARY KEY, stdout TEXT, stderr TEXT, cost_usd REAL,
    input_tokens INTEGER, output_tokens INTEGER, cache_read_tokens INTEGER,
    cache_creation_tokens INTEGER);
CREATE TABLE run_events (id INTEGER PRIMARY KEY, run_id INTEGER, payload TEXT);
CREATE TABLE shadow_decisions (id INTEGER PRIMARY KEY, outcome TEXT);
CREATE TABLE verify_runs (id INTEGER PRIMARY KEY, output_tail TEXT);
CREATE TABLE tree_jobs (id TEXT PRIMARY KEY, goal TEXT NOT NULL, state TEXT NOT NULL,
    manifest TEXT NOT NULL, contract TEXT);
CREATE TABLE work_nodes (id TEXT PRIMARY KEY, root_id TEXT NOT NULL, goal TEXT, status TEXT,
    decisions TEXT NOT NULL DEFAULT '[]', run_id TEXT, closed_at TEXT);
CREATE INDEX work_nodes_root ON work_nodes (root_id);
CREATE TABLE work_node_runs (node_id TEXT NOT NULL, run_id INTEGER NOT NULL,
    PRIMARY KEY (node_id, run_id));
CREATE VIEW tree_run_ids AS
SELECT n.root_id AS root_id, CAST(n.run_id AS INTEGER) AS run_id
FROM work_nodes n WHERE n.run_id IS NOT NULL
UNION
SELECT n.root_id AS root_id, h.run_id AS run_id
FROM work_node_runs h JOIN work_nodes n ON n.id = h.node_id;
CREATE VIEW tree_run_costs AS
SELECT t.root_id AS root_id, COUNT(r.id) AS runs,
    COALESCE(SUM(r.cost_usd), 0.0) AS measured_usd,
    COALESCE(SUM(CASE WHEN r.cost_usd IS NULL THEN 1 ELSE 0 END), 0) AS unmeasured_runs,
    COALESCE(SUM(r.input_tokens), 0) AS input_tokens,
    COALESCE(SUM(r.output_tokens), 0) AS output_tokens,
    COALESCE(SUM(r.cache_read_tokens), 0) AS cache_read_tokens,
    COALESCE(SUM(r.cache_creation_tokens), 0) AS cache_creation_tokens
FROM tree_run_ids t JOIN runs r ON r.id = t.run_id GROUP BY t.root_id;
"""


def build(path: Path) -> None:
    conn = sqlite3.connect(path)
    conn.executescript(SCHEMA)
    conn.executemany(
        "INSERT INTO runs (id, stdout, stderr, cost_usd) VALUES (?, ?, ?, 0.5)",
        [(1, "x" * 100, ""), (2, "y" * 2000, "e"), (3, "z" * 70000, None)],
    )
    conn.execute("INSERT INTO run_events (run_id, payload) VALUES (1, '{}')")
    conn.execute("INSERT INTO shadow_decisions (outcome) VALUES ('ok')")
    conn.execute("INSERT INTO verify_runs (output_tail) VALUES ('tail')")
    conn.executemany(
        "INSERT INTO tree_jobs VALUES (?, 'g', ?, '{}', NULL)",
        [("j1", "done"), ("j2", "running"), ("j3", "done")],
    )
    conn.executemany(
        "INSERT INTO work_nodes (id, root_id, status, run_id, closed_at) VALUES (?, 'root', ?, ?, ?)",
        [("root", "running", "1", None), ("leaf", "done", "2", "2026-12-08")],
    )
    conn.execute("INSERT INTO work_node_runs VALUES ('leaf', 3)")
    conn.commit()
    conn.close()


class DbMeasureTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)
        self.live_dir = self.dir / "live"
        self.live_dir.mkdir()
        self.env = mock.patch.dict(os.environ, {"NUCLEOS_DATA_DIR": str(self.live_dir)})
        self.env.start()
        self.copy = self.dir / "auto-copy.db"
        build(self.copy)

    def tearDown(self):
        self.env.stop()
        self.tmp.cleanup()

    def test_report_on_a_copy(self):
        report = db_measure.measure(self.copy, "root")

        self.assertGreater(report["pages"]["page_count"], 0)
        self.assertIn("freelist_count", report["pages"])

        plan = report["tree_run_costs_plan"]
        self.assertTrue(plan["available"])
        self.assertTrue(plan["plan"])
        self.assertFalse(plan["full_scan_of_runs"], plan["plan"])

        counts = report["row_counts"]
        self.assertEqual(counts["tree_jobs_by_state"], {"done": 2, "running": 1})
        self.assertEqual(counts["work_nodes"], {"closed": 1, "open": 1})
        self.assertEqual(counts["verify_runs"], 1)

        stdout = next(c for c in report["large_columns"] if (c["table"], c["column"]) == ("runs", "stdout"))
        self.assertEqual(stdout["total_bytes"], 100 + 2000 + 70000)
        self.assertEqual(stdout["max_bytes"], 70000)
        self.assertEqual([h["rows"] for h in stdout["histogram"]], [1, 1, 0, 0, 1])
        columns = {(c["table"], c["column"]) for c in report["large_columns"]}
        self.assertIn(("tree_jobs", "manifest"), columns)
        self.assertNotIn(("work_nodes", "pointers"), columns, "absent columns are skipped")

        self.assertIn("runs", {r["table"] for r in report["row_sizes"]})
        if report["dbstat"]["available"]:
            names = {o["name"] for o in report["dbstat"]["objects"]}
            self.assertIn("runs", names)
            self.assertIn("work_nodes_root", names)

        markdown = db_measure.to_markdown(report)
        self.assertIn("tree_run_costs WHERE root_id = ?", markdown)
        self.assertIn("runs.stdout", markdown)

    def test_the_copy_is_left_untouched(self):
        before = self.copy.read_bytes()
        db_measure.measure(self.copy)
        self.assertEqual(self.copy.read_bytes(), before)
        self.assertFalse(Path(str(self.copy) + "-wal").exists())

    def test_classify_plan(self):
        pushed = db_measure.classify_plan(
            ["SEARCH n USING INDEX work_nodes_root (root_id=?)", "SEARCH r USING INTEGER PRIMARY KEY (rowid=?)"]
        )
        self.assertTrue(pushed["predicate_pushed"])
        scanned = db_measure.classify_plan(["SCAN r", "SEARCH n USING INDEX work_nodes_root (root_id=?)"])
        self.assertTrue(scanned["full_scan_of_runs"])
        self.assertFalse(scanned["predicate_pushed"])

    def test_refuses_the_live_database(self):
        live = self.live_dir / "nucleos.db"
        build(live)
        with self.assertRaises(db_measure.LiveDatabaseRefused):
            db_measure.measure(live)
        self.assertEqual(db_measure.main([str(live)]), 2)

    def test_refuses_a_file_with_a_wal_beside_it(self):
        Path(str(self.copy) + "-wal").write_bytes(b"")
        with self.assertRaises(db_measure.LiveDatabaseRefused):
            db_measure.measure(self.copy)


if __name__ == "__main__":
    unittest.main()
