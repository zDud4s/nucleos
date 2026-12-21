#!/usr/bin/env python3
"""Cover `scripts/bench_report.py` against a small temp sqlite fixture.

Run:  python scripts/test-bench-report.py
"""

import importlib.util
import json
import sqlite3
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("bench_report", HERE / "bench_report.py")
br = importlib.util.module_from_spec(spec)
sys.modules["bench_report"] = br
spec.loader.exec_module(br)

T = "2026-12-20T10:{:02d}:00+00:00"

SCHEMA = """
CREATE TABLE tree_jobs (id TEXT PRIMARY KEY, root_node_id TEXT, project_id TEXT, state TEXT,
  manifest TEXT, created_at TEXT);
CREATE TABLE tree_journal (id INTEGER PRIMARY KEY, tree_job_id TEXT, node_id TEXT, at TEXT, kind TEXT);
CREATE TABLE work_nodes (id TEXT PRIMARY KEY, root_id TEXT, parent_id TEXT, kind TEXT, status TEXT,
  run_id TEXT, created_at TEXT, closed_at TEXT, tree_job_id TEXT, changed_lines INTEGER);
CREATE TABLE work_node_runs (node_id TEXT, run_id INTEGER);
CREATE TABLE runs (id INTEGER PRIMARY KEY, project_id TEXT, created_at TEXT, completed_at TEXT, model TEXT,
  cost_usd REAL, input_tokens INTEGER, output_tokens INTEGER, cache_read_tokens INTEGER,
  cache_creation_tokens INTEGER, thought_tokens INTEGER);
CREATE TABLE verify_runs (id INTEGER PRIMARY KEY, project_id TEXT, scope TEXT, origin TEXT,
  group_name TEXT, status TEXT, duration_ms INTEGER);
CREATE TABLE tree_launches (seq INTEGER PRIMARY KEY, node_id TEXT, key TEXT, project_id TEXT);
CREATE TABLE vcs_requests (id INTEGER PRIMARY KEY, project_id TEXT, attempts INTEGER,
  resolution_attempts INTEGER);
CREATE TABLE decisions (id TEXT PRIMARY KEY, tree_id TEXT, status TEXT, origin TEXT);
"""


def make_db(path, drop=()):
    conn = sqlite3.connect(path)
    conn.executescript(SCHEMA)
    manifest = {"branches": {"a": {"conflict_attempts": 2, "merge_retries": 1, "autofmt_runs": 3},
                             "b": {"conflict_attempts": 1}},
                "start_rebases": [{}, {}]}
    conn.execute("INSERT INTO tree_jobs VALUES ('t1','root','p1','finished',?,?)",
                 (json.dumps(manifest), T.format(0)))
    conn.execute("INSERT INTO tree_jobs VALUES ('tx','rootx','other','finished','{}',?)", (T.format(0),))
    conn.execute("INSERT INTO tree_journal VALUES (1,'t1','root',?, 'merge')", (T.format(5),))
    conn.execute("INSERT INTO tree_journal VALUES (2,'t1','root',?, 'close')", (T.format(30),))
    # leaf A 0-10, leaf B 5-15 (overlap 5), leaf C 20-30 (gap 15-20)
    for nid, kind, s, e in (("root", "root", 0, 30), ("A", "leaf", 0, 10), ("B", "leaf", 5, 15),
                            ("C", "leaf", 20, 30)):
        conn.execute("INSERT INTO work_nodes VALUES (?,?,?,?,'done',NULL,?,?,'t1',NULL)",
                     (nid, "root", None if nid == "root" else "root", kind, T.format(s), T.format(e)))
    # node A has two runs: 0-4 and 6-10 -> gap 2 min; B one run
    conn.executemany("INSERT INTO runs VALUES (?,?,?,?,?,?,?,?,?,?,?)", [
        (1, "p1", T.format(0), T.format(4), "m1", 1.0, 100, 10, 1000, 50, 5),
        (2, "p1", T.format(6), T.format(10), "m1", 1.0, 100, 10, 1000, 50, 5),
        (3, "p1", T.format(5), T.format(15), "m1", None, None, None, None, None, None),
    ])
    conn.executemany("INSERT INTO work_node_runs VALUES (?,?)", [("A", 1), ("A", 2), ("B", 3)])
    conn.executemany("INSERT INTO verify_runs VALUES (?,?,?,?,?,?,?)", [
        (1, "p1", "full", "gate", "core", "passed", 60_000),
        (2, "p1", "full", "gate", "core", "failed", 60_000),
        (3, "other", "full", "gate", "core", "passed", 999_999),
    ])
    conn.executemany("INSERT INTO tree_launches (node_id, key, project_id) VALUES (?,?,?)", [
        ("A", "rescue-0", "p1"), ("A", "resolve-7", "p1"), ("A", "initial", "p1"), ("Z", "rescue-9", "zz")])
    conn.execute("INSERT INTO vcs_requests VALUES (1,'p1',3,2)")
    conn.execute("INSERT INTO vcs_requests VALUES (2,'other',9,9)")
    conn.executemany("INSERT INTO decisions VALUES (?,?,?,?)", [
        ("d1", "t1", "answered", "tree"), ("d2", "tx", "open", "tree"), ("d3", None, "open", "browser")])
    for table in drop:
        conn.execute(f"DROP TABLE {table}")
    conn.commit()
    conn.close()


PRICE = {"default": {"input": 1.0, "output": 2.0, "cache_read": 0.5, "cache_creation": 1.5}}


class BenchReportTest(unittest.TestCase):
    def report(self, drop=(), price=PRICE):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        path = Path(tmp.name) / "nucleos.db"
        make_db(path, drop)
        db = br.Db(path)
        self.addCleanup(db.conn.close)
        return br.build_report(db, "p1", "R0", price), tmp

    def test_parallelism_overlap(self):
        rep, _ = self.report()
        self.assertEqual(rep["parallelism"]["max"], 2)
        # area 10 + 10 + 0(gap) + 10 = 5*1 + 5*2 + 5*1 + 5*0 + 10*1 = 30 over 30 min
        self.assertAlmostEqual(rep["parallelism"]["mean"], 1.0)

    def test_touching_intervals_do_not_overlap(self):
        a, b = br.parse_ts(T.format(0)), br.parse_ts(T.format(5))
        c = br.parse_ts(T.format(10))
        self.assertEqual(br.parallelism([(a, b), (b, c)])[0], 1)

    def test_total_time_uses_the_root_close(self):
        rep, _ = self.report()
        self.assertEqual(rep["total_time"]["total_seconds"], 30 * 60)

    def test_dispatch_latency(self):
        rep, _ = self.report()
        lat = rep["dispatch_latency_seconds"]
        self.assertEqual(lat["count"], 1)
        self.assertEqual(lat["median"], 120.0)

    def test_tokens_cost_and_null_runs(self):
        rep, _ = self.report()
        self.assertEqual(rep["tokens"]["tokens"]["input"], 200)
        self.assertEqual(rep["tokens"]["tokens"]["thought"], 10)
        expected = (200 * 1.0 + 20 * 2.0 + 2000 * 0.5 + 100 * 1.5) / 1_000_000
        self.assertAlmostEqual(rep["tokens"]["cost_usd_table"], expected)
        self.assertEqual(rep["tokens"]["cost_usd_ledger_crosscheck"], 2.0)
        self.assertTrue(any("no token counts" in g["why"] for g in rep["gaps"]))

    def test_gates_filtered_by_project_and_verification_fraction(self):
        rep, _ = self.report()
        self.assertEqual(rep["gates"]["count"], 2)
        self.assertEqual(rep["gates"]["total_duration_ms"], 120_000)
        self.assertEqual(rep["gates"]["by_status"], {"passed": 1, "failed": 1})
        self.assertEqual(rep["gates"]["red"], 1)
        # leaf seconds: 10 + 10 + 10 minutes = 1800 s; gates 120 s
        self.assertAlmostEqual(rep["verification_fraction"], 120 / 1800)

    def test_rescues_conflicts_and_decisions(self):
        rep, _ = self.report()
        self.assertEqual(rep["launches"], {"rescue": 1, "resolve": 1})
        c = rep["conflicts"]
        self.assertEqual((c["vcs_requests"], c["vcs_attempts"], c["vcs_resolution_attempts"]), (1, 3, 2))
        self.assertEqual((c["conflict_attempts"], c["merge_retries"], c["autofmt_runs"], c["start_rebases"]),
                         (3, 1, 3, 2))
        self.assertEqual(rep["owner_decisions"]["count"], 1)
        self.assertEqual(rep["rework"], 2)

    def test_missing_table_becomes_a_gap_not_an_error(self):
        rep, _ = self.report(drop=("verify_runs", "decisions"))
        self.assertIsNone(rep["gates"]["count"])
        self.assertIsNone(rep["verification_fraction"])
        self.assertIsNone(rep["owner_decisions"]["count"])
        why = " ".join(g["why"] for g in rep["gaps"])
        self.assertIn("table verify_runs is missing", why)
        self.assertIn("table decisions is missing", why)

    def test_no_price_table_is_a_gap(self):
        rep, _ = self.report(price=None)
        self.assertIsNone(rep["tokens"]["cost_usd_table"])
        self.assertTrue(any(g["metric"] == "cost" for g in rep["gaps"]))

    def test_cli_writes_json_and_appends_csv(self):
        with tempfile.TemporaryDirectory() as tmp:
            db = Path(tmp) / "nucleos.db"
            make_db(db)
            price = Path(tmp) / "price.json"
            price.write_text(json.dumps(PRICE))
            out = Path(tmp) / "out"
            argv = ["--db", str(db), "--project-id", "p1", "--run-id", "R0",
                    "--price-table", str(price), "--out", str(out)]
            self.assertEqual(br.main(argv), 0)
            self.assertEqual(br.main(argv), 0)
            self.assertTrue((out / "R0.json").exists())
            self.assertEqual(len((out / "runs.csv").read_text().strip().splitlines()), 3)  # header + 2
            self.assertEqual(len((out / "nodes.csv").read_text().strip().splitlines()), 1 + 2 * 4)

    def test_database_is_opened_read_only(self):
        with tempfile.TemporaryDirectory() as tmp:
            db = Path(tmp) / "nucleos.db"
            make_db(db)
            handle = br.Db(db)
            try:
                with self.assertRaises(sqlite3.OperationalError):
                    handle.conn.execute("DELETE FROM runs")
            finally:
                handle.conn.close()


if __name__ == "__main__":
    unittest.main()
