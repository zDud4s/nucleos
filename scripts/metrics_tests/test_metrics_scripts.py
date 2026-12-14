import contextlib
import io
import json
import os
import sqlite3
import sys
import tempfile
import unittest
from datetime import datetime, timedelta, timezone
from pathlib import Path

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import leaf_initial_context as lic  # noqa: E402
import tree_autonomy_rate as tar  # noqa: E402

# The leaf self-check A/B judge lives in tree_autonomy_rate.py (`self-check-ab`).
ab = tar
HERE = Path(__file__).resolve().parent
T0 = datetime(2026, 12, 1, tzinfo=timezone.utc)


def fixture():
    c = sqlite3.connect(":memory:")
    c.executescript(
        """
        CREATE TABLE tree_jobs (id TEXT, state TEXT, updated_at TEXT);
        CREATE TABLE decisions (id TEXT, tree_id TEXT, answer TEXT, origin TEXT);
        CREATE TABLE work_nodes (id TEXT, kind TEXT, status TEXT, tree_job_id TEXT);
        CREATE TABLE work_node_runs (node_id TEXT, run_id INTEGER);
        CREATE TABLE runs (id INTEGER, created_at TEXT);
        CREATE TABLE run_events (run_id INTEGER, seq INTEGER, kind TEXT, payload TEXT);
        """
    )
    return c


class AutonomyRate(unittest.TestCase):
    def test_counts_jobs_without_owner_answer(self):
        c = fixture()
        c.executemany(
            "INSERT INTO tree_jobs VALUES (?,?,?)",
            [("a", "finished", "2026-11-10"), ("b", "finished", "2026-11-10"),
             ("c", "open", "2026-11-10"), ("old", "finished", "2026-01-01")],
        )
        c.executemany(
            "INSERT INTO decisions VALUES (?,?,?,?)",
            [("1", "a", "yes", "shell"), ("2", "b", "ok", "auto_default"), ("3", "b", None, "agent")],
        )
        c.executemany(
            "INSERT INTO work_nodes VALUES (?,?,?,?)",
            [("n1", "leaf", "done", "a"), ("n2", "leaf", "failed", "b"), ("n3", "leaf", "blocked", "b")],
        )
        r = tar.measure(c, "2026-11-01")
        self.assertEqual((r["terminated_jobs"], r["without_intervention"]), (2, 1))
        self.assertEqual(r["rate"], 0.5)
        self.assertEqual((r["nodes_total"], r["nodes_blocked"], r["nodes_failed"]), (3, 1, 1))

    def test_empty_window(self):
        self.assertIsNone(tar.measure(fixture(), "2026-11-01")["rate"])


class LeafContext(unittest.TestCase):
    def test_before_after_medians(self):
        c = fixture()
        c.execute("INSERT INTO work_nodes VALUES ('n','leaf','done','j')")
        usage = lambda i, w, r: json.dumps(
            {"message": {"usage": {"input_tokens": i, "cache_creation_input_tokens": w,
                                   "cache_read_input_tokens": r}}})
        runs = [(1, "2026-11-05", 100), (2, "2026-11-06", 300), (3, "2026-11-12", 50)]
        for rid, created, tokens in runs:
            c.execute("INSERT INTO runs VALUES (?,?)", (rid, created))
            c.execute("INSERT INTO work_node_runs VALUES ('n',?)", (rid,))
            c.execute("INSERT INTO run_events VALUES (?,1,'assistant',?)", (rid, usage(1, tokens - 1, 0)))
        before, after = lic.measure(c, "2026-10-29", "2026-11-10", "2026-11-11T06:00:00")
        self.assertEqual((before, after), ([100, 300], [50]))

    def test_shared_fixture_matches_the_value_the_daemon_stores(self):
        """The same stream and expected number are checked by the Rust test in
        core/src/execution/runs/context_given.rs (`initial_context` is `runs.initial_context`)."""
        here = os.path.join(os.path.dirname(__file__), "fixtures")
        with open(os.path.join(here, "leaf_initial_context_stream.jsonl"), encoding="utf-8") as f:
            lines = [line for line in f.read().splitlines() if line.strip()]
        with open(os.path.join(here, "leaf_initial_context_expected.txt"), encoding="utf-8") as f:
            expected = int(f.read().strip())
        c = fixture()
        c.execute("INSERT INTO work_nodes VALUES ('n','leaf','done','j')")
        c.execute("INSERT INTO runs VALUES (1,'2026-11-12')")
        c.execute("INSERT INTO work_node_runs VALUES ('n',1)")
        for seq, line in enumerate(lines):
            c.execute(
                "INSERT INTO run_events VALUES (1,?,?,?)",
                (seq, json.loads(line)["type"], line),
            )
        before, after = lic.measure(c, "2026-10-29", "2026-11-10", "2026-11-11T06:00:00")
        self.assertEqual((before, after), ([], [expected]))


def stamp(minutes):
    return (T0 + timedelta(minutes=minutes)).strftime("%Y-%m-%dT%H:%M:%S%z")


def check(agent, at, exit=0, wait=10, run=60):
    return {
        "ts": stamp(at),
        "end": stamp(at + (wait + run) / 60),
        "agent": f"leaf-{agent}",
        "argv0": "cargo",
        "argv": ["cargo", "check", "-p", "nucleos", "--tests"],
        "exit": exit,
        "wait_queue_s": wait,
        "wait_slot_s": 0,
        "run_s": run,
    }


def gate(at, run=600, exit=0, slot=30):
    return {
        "ts": stamp(at),
        "end": stamp(at + run / 60),
        "agent": None,
        "argv0": "bash",
        "argv": ["bash", "scripts/gates.sh"],
        "exit": exit,
        "wait_queue_s": 0,
        "wait_slot_s": slot,
        "run_s": run,
    }


def other(agent, at):
    return {"ts": stamp(at), "end": stamp(at + 1), "agent": f"leaf-{agent}", "argv0": "cargo",
            "argv": ["cargo", "fmt", "-p", "nucleos"], "exit": 0, "wait_queue_s": 0, "run_s": 5}


class AutonomyRateOrigins(unittest.TestCase):
    def db(self):
        conn = sqlite3.connect(":memory:")
        conn.executescript(
            "CREATE TABLE tree_jobs (id TEXT, state TEXT, updated_at TEXT);"
            "CREATE TABLE decisions (tree_id TEXT, answer TEXT, origin TEXT);"
            "CREATE TABLE work_nodes (id TEXT, tree_job_id TEXT, status TEXT);"
        )
        return conn

    def test_owner_answers_count_as_intervention_and_machine_ones_do_not(self):
        conn = self.db()
        conn.executemany("INSERT INTO tree_jobs VALUES (?,?,?)", [
            ("a", "done", "2026-12-02"), ("b", "done", "2026-12-02"), ("c", "failed", "2026-12-02"),
            ("d", "open", "2026-12-02"), ("e", "done", "2026-11-01"),
        ])
        conn.executemany("INSERT INTO decisions VALUES (?,?,?)", [
            ("a", "yes", "driver"), ("b", "ok", "auto_default"), ("c", None, "shell"),
        ])
        conn.executemany("INSERT INTO work_nodes VALUES (?,?,?)", [
            ("n1", "a", "done"), ("n2", "b", "blocked"), ("n3", "c", "failed"), ("n4", "c", "failed"),
        ])
        res = tar.measure(conn, "2026-12-01")
        self.assertEqual((res["terminated_jobs"], res["without_intervention"]), (3, 2))
        self.assertEqual(res["rate"], 0.6667)
        self.assertEqual((res["nodes_blocked"], res["nodes_failed"], res["nodes_total"]), (1, 2, 4))

    def test_main_without_a_subcommand_still_measures_the_rate(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "n.db"
            conn = sqlite3.connect(path)
            conn.executescript(
                "CREATE TABLE tree_jobs (id TEXT, state TEXT, updated_at TEXT);"
                "CREATE TABLE decisions (tree_id TEXT, answer TEXT, origin TEXT);"
                "CREATE TABLE work_nodes (id TEXT, tree_job_id TEXT, status TEXT);"
                "INSERT INTO tree_jobs VALUES ('a', 'done', '2026-12-02');"
            )
            conn.commit()
            conn.close()
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                code = tar.main(["--db", str(path), "--since", "2026-12-01"])
        self.assertEqual(code, 0)
        self.assertEqual(json.loads(out.getvalue().strip().split("\n")[-1])["rate"], 1.0)


class SelfCheckClassify(unittest.TestCase):
    def test_a_leaf_cargo_check_with_tests_is_a_self_check(self):
        self.assertTrue(ab.is_check(check("x", 0)))
        record = check("x", 0)
        record["argv"] = ["C:\\Users\\u\\.cargo\\bin\\cargo.exe", "clippy", "--tests"]
        self.assertTrue(ab.is_check(record))

    def test_other_commands_are_not_self_checks(self):
        self.assertFalse(ab.is_check(other("x", 0)))
        no_tests = check("x", 0)
        no_tests["argv"] = ["cargo", "check", "-p", "nucleos"]
        self.assertFalse(ab.is_check(no_tests))
        not_leaf = check("x", 0)
        not_leaf["agent"] = "driver"
        self.assertFalse(ab.is_check(not_leaf))
        self.assertFalse(ab.is_check(gate(0)))

    def test_a_gate_is_any_command_running_gates_sh(self):
        self.assertTrue(ab.is_gate(gate(0)))
        self.assertFalse(ab.is_gate(check("x", 0)))

    def test_both_timestamp_forms_parse(self):
        self.assertEqual(ab.parse_ts("2026-12-08T21:48:38+0000"), datetime(2026, 12, 8, 21, 48, 38, tzinfo=timezone.utc))
        self.assertEqual(ab.parse_ts("2026-12-08T21:48:38Z"), datetime(2026, 12, 8, 21, 48, 38, tzinfo=timezone.utc))
        self.assertIsNone(ab.parse_ts("nonsense"))


class SelfCheckCriteria(unittest.TestCase):
    def test_a_red_fixed_by_a_later_green_is_caught_and_a_red_left_red_is_not(self):
        checks = [check("a", 0, exit=101), check("a", 5, exit=0), check("b", 0, exit=101), check("c", 0, exit=75)]
        self.assertEqual(ab.caught_reds(checks), 1)

    def test_p90_uses_the_nearest_rank(self):
        self.assertEqual(ab.percentile(list(range(1, 11)), 0.9), 9)
        self.assertIsNone(ab.percentile([], 0.9))

    def test_slowdown_is_per_concurrent_check(self):
        pairs = [(110, 1), (110, 1), (100, 0), (100, 0)]
        self.assertAlmostEqual(ab.slowdown_of(pairs), 0.10)
        self.assertAlmostEqual(ab.slowdown_of([(120, 2), (100, 0)]), 0.10)
        self.assertIsNone(ab.slowdown_of([(110, 1)]))

    def test_a_gate_overlaps_only_checks_running_at_the_same_time(self):
        pairs = ab.gate_overlap([gate(0, run=600)], [check("a", 5), check("b", 30)])
        self.assertEqual(pairs, [(600.0, 1)])


class SelfCheckJudge(unittest.TestCase):
    def db(self, statuses):
        conn = sqlite3.connect(":memory:")
        conn.execute("CREATE TABLE work_nodes (id TEXT, status TEXT)")
        conn.executemany("INSERT INTO work_nodes VALUES (?,?)", statuses.items())
        return conn

    def good_week(self):
        records = []
        for i in range(8):
            at = i * 600
            records += [check(f"t{i}", at, exit=101), check(f"t{i}", at + 5, exit=0), other(f"c{i}", at)]
        for i in range(6):
            records.append(gate(4 + i * 600, run=600))  # overlaps leaf t{i}'s green check
            records.append(gate(300 + i * 600, run=600))
        for i in range(6):
            records.append(gate(-10080 + i * 600, run=600, exit=1, slot=30))
        return records

    def test_a_good_week_keeps_the_self_check(self):
        statuses = {f"t{i}": "done" for i in range(8)}
        res = ab.judge(self.good_week(), T0, T0 + timedelta(days=7), self.db(statuses))
        self.assertEqual((res["treated_leaves"], res["control_leaves"]), (8, 8))
        self.assertEqual(res["c1_gain"]["caught_reds"], 8)
        self.assertTrue(res["c1_gain"]["pass"])
        self.assertEqual(res["c2_false_positives"]["count"], 0)
        self.assertTrue(res["c3_latency"]["pass"])
        self.assertTrue(res["c4_gate_slowdown"]["pass"])
        self.assertFalse(res["review"]["turn_off"])
        self.assertEqual(res["verdict"], "keep")

    def test_false_positives_past_one_in_eight_turn_it_off(self):
        records = self.good_week()
        for i in range(2):
            records.append(check(f"t{i}", i * 600 + 9, exit=101))
        statuses = {f"t{i}": ("blocked" if i < 2 else "done") for i in range(8)}
        res = ab.judge(records, T0, T0 + timedelta(days=7), self.db(statuses))
        self.assertEqual(res["c2_false_positives"]["count"], 2)
        self.assertFalse(res["c2_false_positives"]["pass"])
        self.assertEqual(res["verdict"], "off")

    def test_slow_checks_fail_the_latency_criterion(self):
        records = [check(f"t{i}", i * 60, wait=500, run=200) for i in range(6)]
        res = ab.judge(records, T0, T0 + timedelta(days=7))
        self.assertEqual(res["c3_latency"]["p90_s"], 700)
        self.assertFalse(res["c3_latency"]["pass"])
        self.assertEqual(res["verdict"], "off")

    def test_timeouts_past_ten_percent_fail_the_latency_criterion(self):
        records = [check(f"t{i}", i * 60, exit=(75 if i < 2 else 0)) for i in range(10)]
        self.assertFalse(ab.judge(records, T0, T0 + timedelta(days=7))["c3_latency"]["pass"])

    def test_gate_slot_wait_up_more_than_ten_percent_turns_it_off(self):
        records = [gate(-10080 + i * 60, exit=1, slot=100) for i in range(5)]
        records += [gate(i * 60, exit=0, slot=120) for i in range(5)]
        review = ab.gate_review(records, T0, T0 + timedelta(days=7))
        self.assertTrue(review["turn_off"])

    def test_a_red_rate_that_does_not_fall_turns_it_off(self):
        records = [gate(-10080 + i * 60, exit=(1 if i == 0 else 0)) for i in range(5)]
        records += [gate(i * 60, exit=(1 if i == 0 else 0)) for i in range(5)]
        self.assertTrue(ab.gate_review(records, T0, T0 + timedelta(days=7))["turn_off"])

    def test_too_few_samples_is_inconclusive_and_no_database_leaves_c2_open(self):
        res = ab.judge([check("a", 0)], T0, T0 + timedelta(days=7))
        self.assertIsNone(res["c1_gain"]["pass"])
        self.assertIsNone(res["c2_false_positives"]["count"])
        self.assertEqual(res["verdict"], "inconclusive")

    def test_the_subcommand_reads_a_log_file_and_prints_the_json_last(self):
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "log.jsonl"
            log.write_text("\n".join(json.dumps(r) for r in self.good_week()) + "\nnot json\n", encoding="utf-8")
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                code = tar.main(
                    ["self-check-ab", "--log", str(log), "--db", str(Path(tmp) / "none.db"), "--since", T0.isoformat()]
                )
        self.assertEqual(code, 0)
        res = json.loads(out.getvalue().strip().split("\n")[-1])
        self.assertEqual(res["checks"], 16)
        self.assertIn(res["verdict"], ("keep", "off", "inconclusive"))

    def test_a_missing_log_is_an_empty_week(self):
        self.assertEqual(ab.read_log(str(HERE / "no-such-log.jsonl")), [])


if __name__ == "__main__":
    unittest.main()
