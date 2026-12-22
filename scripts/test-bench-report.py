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
        self.assertEqual((rep["launches"]["rescue"], rep["launches"]["resolve"]), (1, 1))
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


RICH = """
CREATE TABLE tree_jobs (id TEXT PRIMARY KEY, root_node_id TEXT, project_id TEXT, state TEXT, manifest TEXT,
  created_at TEXT, updated_at TEXT);
CREATE TABLE tree_journal (id INTEGER PRIMARY KEY, tree_job_id TEXT, node_id TEXT, at TEXT, kind TEXT,
  payload TEXT);
CREATE TABLE work_nodes (id TEXT PRIMARY KEY, root_id TEXT, parent_id TEXT, kind TEXT, status TEXT,
  run_id TEXT, created_at TEXT, closed_at TEXT, tree_job_id TEXT, changed_lines INTEGER);
CREATE TABLE work_node_runs (node_id TEXT, run_id INTEGER);
CREATE TABLE runs (id INTEGER PRIMARY KEY, project_id TEXT, created_at TEXT, completed_at TEXT, model TEXT,
  cost_usd REAL, input_tokens INTEGER, output_tokens INTEGER, cache_read_tokens INTEGER,
  cache_creation_tokens INTEGER, thought_tokens INTEGER);
CREATE TABLE verify_runs (id INTEGER PRIMARY KEY, project_id TEXT, scope TEXT, origin TEXT, origin_id INTEGER,
  group_name TEXT, status TEXT, duration_ms INTEGER, started_at TEXT, finished_at TEXT);
CREATE TABLE tree_launches (seq INTEGER PRIMARY KEY, node_id TEXT, key TEXT, project_id TEXT, created_at TEXT);
CREATE TABLE vcs_requests (id INTEGER PRIMARY KEY, op TEXT, project_id TEXT, status TEXT, attempts INTEGER,
  resolution_attempts INTEGER, failure_reason TEXT, output_tail TEXT, finished_at TEXT);
CREATE TABLE decisions (id TEXT PRIMARY KEY, tree_id TEXT, node_id TEXT, status TEXT, origin TEXT, at TEXT,
  answered_at TEXT, closed_at TEXT);
"""


def make_rich_db(path):
    """A tree whose leaf is green at 10:04 but lands at 10:40, behind two owner waits."""
    conn = sqlite3.connect(path)
    conn.executescript(RICH)
    conn.execute("INSERT INTO tree_jobs VALUES ('p1','root','p1','finished','{}',?,?)", (T.format(0), T.format(55)))
    # an auto-fix tree that overlaps the main one (10:20 - 10:50) and ends inside it
    conn.execute("INSERT INTO tree_jobs VALUES ('fix-1','root2','p1','finished','{}',?,?)",
                 (T.format(20), T.format(50)))
    for nid, root, parent, kind, status, s, e in (
            ("root", "root", None, "root", "done", 0, 5), ("leaf", "root", "root", "leaf", "done", 1, 40),
            ("root2", "root2", None, "root", "failed", 20, 50),
            ("open", "root", "root", "leaf", "running", 2, None)):
        conn.execute("INSERT INTO work_nodes VALUES (?,?,?,?,?,NULL,?,?,'p1',NULL)",
                     (nid, root, parent, kind, status, T.format(s), T.format(e) if e is not None else None))
    J = "INSERT INTO tree_journal (tree_job_id, node_id, at, kind, payload) VALUES ('p1',?,?,?,?)"
    for node, at, kind, payload in (
            ("root", 5, "close", None), ("leaf", 3, "close", None), ("leaf", 4, "run_closed", None),
            ("leaf", 40, "merge", None),
            ("leaf", 5, "decision_asked", '{"decision_id":"d1"}'),
            ("leaf", 20, "decision_answered", '{"decision_id":"d1"}'),
            ("root", 30, "decision_asked", '{"decision_id":"d2"}'),
            ("root", 35, "decision_asked", '{"decision_id":"d3"}'),
            ("root", 50, "decision_answered", '{"decision_id":"d3"}'),
            ("open", 9, "park", None)):
        conn.execute(J, (node, T.format(at), kind, payload))
    conn.executemany("INSERT INTO runs (id, project_id, created_at, completed_at) VALUES (?,?,?,?)",
                     [(1, "p1", T.format(1), T.format(4)), (2, "p1", T.format(2), None),
                      (3, "p1", T.format(11), T.format(12))])
    conn.executemany("INSERT INTO work_node_runs VALUES (?,?)", [("leaf", 1), ("leaf", 3)])
    # decision rows: `at` of an answered one is rewritten to the answer time
    conn.executemany("INSERT INTO decisions VALUES (?,?,?,?,?,?,?,?)", [
        ("d1", "p1", "leaf", "answered", "conductor", T.format(20), T.format(20), None),
        ("d2", "p1", "root", "closed", "agent", T.format(30), None, T.format(31)),
        ("d3", "p1", "root", "answered", "conductor", T.format(50), T.format(50), None)])
    # two gate executions (origin_id 7 and 8), three test groups each; 8 has a red group
    for oid, statuses in ((7, ("passed", "passed", "passed")), (8, ("passed", "failed", "superseded"))):
        for i, st in enumerate(statuses):
            conn.execute("INSERT INTO verify_runs VALUES (NULL,'p1','scope','verify',?,?,?,?,?,?)",
                         (oid, f"g{i}", st, 10_000, T.format(6 + oid), T.format(7 + oid)))
    conn.executemany("INSERT INTO tree_launches (node_id, key, project_id, created_at) VALUES (?,?,?,?)", [
        ("leaf", "rescue-1", "p1", T.format(11)), ("leaf", "rescue-2", "p1", T.format(30)),
        ("leaf", "fix-3", "p1", T.format(31))])
    conn.executemany("INSERT INTO vcs_requests VALUES (?,?,?,?,?,?,?,?,?)", [
        (1, "merge", "p1", "succeeded", 0, 0, None, "ok", T.format(56)),
        (2, "merge", "p1", "blocked", 0, 0, "master is checked out with uncommitted work", "x", T.format(41)),
        (3, "merge", "p1", "blocked", 0, 0, "master is checked out with uncommitted work", "x", T.format(42)),
        (4, "merge", "p1", "failed", 0, 0, None, "Committer identity unknown\n*** Please tell me who you are.",
         T.format(43)),
        (5, "merge", "other", "failed", 0, 0, "unrelated", "", T.format(44))])
    conn.commit()
    conn.close()


class FixedMetricsTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        path = Path(tmp.name) / "nucleos.db"
        make_rich_db(path)
        db = br.Db(path)
        self.addCleanup(db.conn.close)
        self.rep = br.build_report(db, "p1", "R", None)

    def test_wall_time_spans_to_the_landing_and_splits_owner_wait(self):
        tt = self.rep["total_time"]
        # tree 10:00, last event is the merge request finished at 10:56
        self.assertEqual(tt["total_seconds"], 56 * 60)
        self.assertEqual(tt["per_tree"][0]["end_source"], "vcs_merge")
        # d1 10:05-10:20, d2 re-asked: 10:30 -> next ask 10:35, d3 10:35-10:50
        self.assertEqual(tt["owner_wait"]["seconds"], (15 + 5 + 15) * 60)
        self.assertEqual(tt["compute_seconds"], (56 - 35) * 60)
        self.assertEqual(tt["owner_wait"]["decisions"], 3)

    def test_total_is_the_union_of_overlapping_trees(self):
        tt = self.rep["total_time"]
        self.assertEqual([t["tree_id"] for t in tt["extra_trees"]], ["fix-1"])
        self.assertEqual(tt["extra_trees"][0]["seconds"], 30 * 60)
        self.assertEqual(tt["span_seconds"], tt["total_seconds"])  # not 56 + 30 minutes

    def test_leaf_seconds_end_at_the_work_not_at_the_landing(self):
        rows = {n["node_id"]: n for n in self.rep["node_rows"]}
        # created 10:01; close 10:03, run_closed 10:04, last run (a rescue) ends 10:12; closed_at (10:40)
        # is the merge. Decision d1 (10:05-10:20) overlaps 7 minutes of the window and is owner time.
        self.assertEqual(rows["leaf"]["seconds"], 11 * 60)
        self.assertEqual(rows["leaf"]["active_seconds"], 4 * 60)
        self.assertEqual(rows["leaf"]["window_source"], "work_end")
        self.assertEqual(rows["leaf"]["closed_at"], T.format(40))

    def test_open_leaf_falls_back_and_is_flagged(self):
        rows = {n["node_id"]: n for n in self.rep["node_rows"]}
        # status running, closed_at NULL, one run with no end, only a park entry at 10:09
        self.assertEqual(rows["open"]["window_source"], "last_journal_event")
        self.assertEqual(rows["open"]["seconds"], 7 * 60)
        self.assertEqual(self.rep["nodes"]["leaf_seconds"], (4 + 7) * 60)
        self.assertEqual(self.rep["nodes"]["leaf_window_seconds"], (11 + 7) * 60)
        self.assertTrue(any(g["metric"] == "leaf_seconds" and "open" in g["why"] for g in self.rep["gaps"]))
        self.assertIsNotNone(self.rep["parallelism"]["max"])
        self.assertIsNotNone(self.rep["verification_fraction"])

    def test_gates_count_executions_not_groups(self):
        g = self.rep["gates"]
        self.assertEqual((g["count"], g["group_runs"]), (2, 6))
        self.assertEqual(g["red"], 1)
        self.assertEqual(g["red_group_runs"], 1)
        self.assertEqual(g["by_gate_status"], {"passed": 1, "failed": 1})
        self.assertEqual(g["by_status"]["passed"], 4)
        self.assertEqual(g["wall_ms"], 60_000.0 * 2)  # 10:13-10:14 and 10:14-10:15 touch: 2 minutes

    def test_rescues_are_the_launch_ledger_confirmed_by_runs(self):
        launches = self.rep["launches"]
        self.assertEqual(launches["rescue"], 2)
        # only rescue-1 (10:11) has a run of the node starting right after it (run 3 at 10:11)
        self.assertEqual(launches["rescue_confirmed_by_run"], 1)

    def test_failed_vcs_requests_are_counted_by_reason(self):
        c = self.rep["conflicts"]
        self.assertEqual(c["vcs_failed"], 3)
        self.assertEqual(c["vcs_failed_by_reason"], {
            "merge blocked: master is checked out with uncommitted work": 2,
            "merge failed: git identity not configured (author/committer unknown)": 1})
        self.assertEqual(c["vcs_by_status"], {"succeeded": 1, "blocked": 2, "failed": 1})


def ms(minute, second=0):
    """Epoch milliseconds of 10:<minute>:<second> on the fixture day."""
    from datetime import datetime
    base = datetime.fromisoformat(T.format(minute).replace("+00:00", "")).replace(
        second=second, tzinfo=__import__("datetime").timezone.utc)
    return int(base.timestamp() * 1000)


def make_timed_db(path):
    """The rich tree with gate rows placed inside the leaf windows and a queue wait on one gate."""
    make_rich_db(path)
    conn = sqlite3.connect(path)
    conn.execute("ALTER TABLE verify_runs ADD COLUMN enqueued_ms INTEGER")
    # gate 7: queued 10:01:30, runs 10:02:00-10:02:40; gate 8: no queue wait, 10:03:00-10:03:30
    conn.execute("UPDATE verify_runs SET started_at=?, finished_at=?, enqueued_ms=? WHERE origin_id=7",
                 (T.format(2), "2026-12-20T10:02:40+00:00", ms(1, 30)))
    conn.execute("UPDATE verify_runs SET started_at=?, finished_at=?, enqueued_ms=? WHERE origin_id=8",
                 (T.format(3), "2026-12-20T10:03:30+00:00", ms(3)))
    conn.commit()
    conn.close()


def write_probe(path, rows, header="iso_utc,probe_elapsed_sum_s,probe_wall_s,cpu_count,load,exit_code"):
    Path(path).write_text(header + "\n" + "\n".join(rows) + "\n", encoding="utf-8")


class NormalizedTimeTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.dir = Path(self.tmp.name)
        make_timed_db(self.dir / "nucleos.db")

    def report(self, probe_rows=None, ref=None, header=None):
        probe = None
        if probe_rows is not None:
            f = self.dir / "probe.csv"
            write_probe(f, probe_rows, *([header] if header else []))
            probe = br.load_probe(f)
        db = br.Db(self.dir / "nucleos.db")
        self.addCleanup(db.conn.close)
        return br.build_report(db, "p1", "R", None, probe, ref)

    def test_components_without_a_probe(self):
        rep = self.report()
        ts = rep["time_split"]
        self.assertAlmostEqual(ts["gate_exec_seconds"], 70.0)  # 40 s + 30 s, groups counted once
        self.assertAlmostEqual(ts["gate_queue_wait_seconds"], 30.0)
        # the two leaves' windows (leaf, open) both hold the gates
        self.assertAlmostEqual(ts["gate_exec_in_leaves_seconds"], 140.0)
        self.assertAlmostEqual(ts["gate_queue_wait_in_leaves_seconds"], 30.0)  # 'open' starts at 10:02
        self.assertAlmostEqual(ts["agent_seconds"], rep["nodes"]["leaf_seconds"] - 170.0)
        self.assertEqual(ts["owner_wait_seconds"], rep["total_time"]["owner_wait"]["seconds"])
        self.assertTrue(any(g["metric"] == "slot_admission_wait" for g in rep["gaps"]))

    def test_missing_probe_is_a_gap_not_a_crash(self):
        rep = self.report()
        ts = rep["time_split"]
        self.assertIsNone(ts["normalized_compute_seconds"])
        self.assertIsNone(ts["normalization_factor"])
        self.assertTrue(any(g["metric"] == "normalization" and "no --probe" in g["why"] for g in rep["gaps"]))
        self.assertEqual(br.load_probe(self.dir / "nope.csv")[0], [])
        self.assertIn("not found", br.load_probe(self.dir / "nope.csv")[1])

    def test_nearest_sample_normalization(self):
        # gate 7 midpoint 10:02:20 -> sample 10:02 (2.0); gate 8 midpoint 10:03:15 -> sample 10:03 (4.0)
        rep = self.report(["2026-12-20T10:02:00+00:00,2.0,3,8,,0", "2026-12-20T10:03:00+00:00,4.0,5,8,,0"], ref=2.0)
        ts = rep["time_split"]
        self.assertAlmostEqual(ts["normalization_factor"], 0.75)  # (30 s * 1.0 + 30 s * 0.5) / 60 s
        self.assertAlmostEqual(ts["normalized_gate_exec_seconds"], 70 * 0.75)
        self.assertAlmostEqual(ts["normalized_compute_seconds"],
                               rep["total_time"]["compute_seconds"] - 70 + 70 * 0.75)
        self.assertAlmostEqual(ts["normalized_compute_excl_queue_seconds"], ts["normalized_compute_seconds"] - 30)
        self.assertAlmostEqual(ts["normalized_leaf_seconds"], ts["agent_seconds"] + 140 * 0.75)
        self.assertEqual(ts["probe"]["rows_unmeasured"], 0)
        self.assertEqual(ts["probe"]["ref_source"], "--probe-ref")

    def test_default_reference_is_the_median_and_failed_probes_are_skipped(self):
        rep = self.report(["2026-12-20T10:02:00+00:00,2.0,3,8,,0", "2026-12-20T10:03:00+00:00,4.0,5,8,,0",
                           "2026-12-20T10:03:00+00:00,99.0,5,8,,1", "2026-12-20T10:04:00+00:00,,5,8,,0"])
        self.assertEqual(rep["time_split"]["probe"]["samples"], 2)
        self.assertEqual(rep["time_split"]["probe"]["ref_seconds"], 3.0)
        self.assertIn("provisional", rep["time_split"]["probe"]["ref_source"])

    def test_probe_too_far_from_the_gates_flags_the_gap(self):
        rep = self.report(["2026-12-19T10:00:00+00:00,2.0,3,8,,0"], ref=2.0)
        ts = rep["time_split"]
        self.assertEqual(ts["probe"]["rows_unmeasured"], 6)
        self.assertIsNone(ts["normalized_compute_seconds"])
        self.assertTrue(any(g["metric"] == "normalization" and "6 of 6" in g["why"] for g in rep["gaps"]))

    def test_probe_without_the_expected_column_is_a_gap(self):
        rep = self.report(["2026-12-20T10:02:00+00:00,2.0"], header="iso_utc,something")
        self.assertIsNone(rep["time_split"]["normalized_compute_seconds"])
        self.assertTrue(any("probe_median_s" in g["why"] for g in rep["gaps"]))

    def test_current_probe_header_with_median_column(self):
        rep = self.report(["2026-12-20T10:02:00+00:00,2.0,1.9,9.0,5,32,0"], ref=2.0,
                          header="iso_utc,probe_median_s,probe_min_s,probe_wall_total_s,runs,cpu_count,exit_code")
        self.assertEqual(rep["time_split"]["probe"]["samples"], 1)
        self.assertAlmostEqual(rep["time_split"]["normalization_factor"], 1.0)

    def test_machine_independent_block(self):
        mi = self.report()["machine_independent"]
        self.assertEqual(mi["gates"], 2)
        self.assertEqual(mi["gate_group_runs"], 6)
        self.assertEqual(mi["gates_red"], 1)
        self.assertEqual(mi["rescues"], 2)
        self.assertEqual(mi["runs"], 2)  # runs linked to nodes
        self.assertIn("input", mi["tokens"])

    def test_cli_accepts_probe_and_probe_ref(self):
        write_probe(self.dir / "p.csv", ["2026-12-20T10:02:00+00:00,2.0,3,8,,0"])
        out = self.dir / "out"
        argv = ["--db", str(self.dir / "nucleos.db"), "--project-id", "p1", "--run-id", "R",
                "--probe", str(self.dir / "p.csv"), "--probe-ref", "2.0", "--out", str(out)]
        self.assertEqual(br.main(argv), 0)
        data = json.loads((out / "R.json").read_text())
        self.assertEqual(data["time_split"]["probe"]["ref_seconds"], 2.0)
        self.assertIn("normalized_compute_seconds", (out / "runs.csv").read_text().splitlines()[0])


if __name__ == "__main__":
    unittest.main()
