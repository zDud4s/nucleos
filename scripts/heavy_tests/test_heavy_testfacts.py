#!/usr/bin/env python3
"""Test-run facts in the broker's log row, and nextest's one retry (`retries = 1`).

Covers `heavy._TestFacts` (counts, build/test split, first failure, flaky), the stderr FLAKY line,
and `heavy_failfirst.parse_failures` not recording a test that passed on retry. The nextest sample
lines follow cargo-nextest's documented output (`TRY 1 FAIL ...` then `FLAKY 2/2 ...`); no real
run is needed.

    python scripts/heavy_tests/test_heavy_testfacts.py -v
"""

from __future__ import annotations

import io
import sys
import unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
sys.path.insert(0, str(HERE.parent))
import heavy  # noqa: E402
import heavy_failfirst as ff  # noqa: E402

NEXTEST_FLAKY = """\
    Starting 4 tests across 2 binaries (1 test skipped)
        PASS [   0.010s] ( 1/4) nx::a one
 TRY 1 FAIL [   0.020s] ( 2/4) nx::a judge_deadline
        PASS [   0.011s] ( 3/4) nx::a three
 TRY 2 PASS [   0.030s] ( 4/4) nx::a judge_deadline
       FLAKY 2/2 [   0.030s] ( 4/4) nx::a judge_deadline
------------
     Summary [   0.5s] 4 tests run: 4 passed (1 flaky), 1 skipped
"""

NEXTEST_RED = """\
    Starting 3 tests across 1 binaries
        PASS [   0.010s] ( 1/3) nx::a one
 TRY 1 FAIL [   0.020s] ( 2/3) nx::a broken
 TRY 2 FAIL [   0.020s] ( 3/3) nx::a broken
        FAIL [   0.020s] ( 3/3) nx::a broken
------------
     Summary [   0.5s] 3 tests run: 2 passed, 1 failed, 0 skipped
        FAIL [   0.020s] ( 3/3) nx::a broken
"""

LIBTEST = """\
   Compiling x v0.1.0
     Running unittests src/lib.rs (target/debug/deps/x-0123456789abcdef.exe)
running 2 tests
test a ... ok
test b ... FAILED
     Running tests/t.rs (target/debug/deps/t-0123456789abcdef.exe)
running 1 test
test c ... ok
"""


def feed(runner: str, text: str) -> "heavy._TestFacts":
    f = heavy._TestFacts(runner, ff.line_event)
    for line in text.splitlines(keepends=True):
        f.feed(line.encode())
    return f


class FailFirstRetryTests(unittest.TestCase):
    def test_a_test_that_passed_on_retry_is_not_a_failure(self):
        self.assertIsNone(ff.parse_failures("nextest", NEXTEST_FLAKY.splitlines(True)))

    def test_a_test_that_failed_its_last_attempt_is_recorded_once(self):
        self.assertEqual(ff.parse_failures("nextest", NEXTEST_RED.splitlines(True)), ["broken"])

    def test_the_collector_keeps_flaky_lines(self):
        c = ff.Collector()
        for line in NEXTEST_FLAKY.splitlines(True):
            c.feed(line.encode())
        self.assertTrue(any("FLAKY" in x for x in c.lines))
        self.assertIsNone(ff.parse_failures("nextest", c.lines))

    def test_a_plain_failure_still_parses(self):
        self.assertEqual(
            ff.parse_failures("nextest", ["        FAIL [   0.020s] ( 3/3) nx::a broken\n"]),
            ["broken"])


class FactsTests(unittest.TestCase):
    def test_nextest_flaky_run(self):
        d = feed("nextest", NEXTEST_FLAKY).fields(10.0)
        self.assertEqual((d["tests_total"], d["tests_done"]), (4, 4))
        self.assertEqual((d["tests_failed"], d["tests_flaky"]), (0, 1))
        self.assertIsNone(d["first_fail_s"])
        self.assertIsNotNone(d["build_s"])
        self.assertAlmostEqual(d["build_s"] + d["test_s"], 10.0, places=2)

    def test_nextest_red_run(self):
        f = feed("nextest", NEXTEST_RED)
        d = f.fields(5.0)
        self.assertEqual((d["tests_failed"], d["tests_flaky"]), (1, 0))
        self.assertIsNotNone(d["first_fail_s"])
        self.assertEqual(f.flaky_names(), [])

    def test_libtest_totals_accumulate_over_binaries(self):
        d = feed("cargo-test", LIBTEST).fields(3.0)
        self.assertEqual((d["tests_total"], d["tests_done"], d["tests_failed"]), (3, 3, 1))
        self.assertIsNone(d["tests_flaky"])
        self.assertIsNotNone(d["build_s"])

    def test_nothing_seen_is_null_not_zero(self):
        d = feed("go", "ok  \tpkg\t0.1s\n").fields(1.0)
        self.assertIsNone(d["tests_total"])
        self.assertIsNone(d["build_s"])
        self.assertIsNone(d["test_s"])
        self.assertEqual(d["tests_failed"], 0)

    def test_go_failure_counts_a_parent_once(self):
        d = feed("go", "--- FAIL: TestA (0.00s)\n    --- FAIL: TestA/sub (0.00s)\n").fields(1.0)
        self.assertEqual(d["tests_failed"], 1)

    def test_names_are_bounded(self):
        f = heavy._TestFacts("go", ff.line_event)
        for i in range(heavy._MAX_FACT_NAMES + 50):
            f.feed(f"--- FAIL: Test{i} (0.00s)\n".encode())
        self.assertEqual(f.fields(1.0)["tests_failed"], heavy._MAX_FACT_NAMES)

    def test_pump_feeds_the_facts(self):
        f = heavy._TestFacts("nextest", ff.line_event)
        stats = heavy._new_stats()
        stats["facts"] = f
        out = io.BytesIO()
        heavy._pump(io.BytesIO(NEXTEST_FLAKY.encode()), out, stats)
        self.assertEqual(out.getvalue(), NEXTEST_FLAKY.encode())  # output is untouched
        self.assertEqual(f.fields(1.0)["tests_flaky"], 1)
        # a FLAKY line is not a failure for the live progress either
        self.assertFalse(stats["progress"].get("failed"))


class RowTests(unittest.TestCase):
    def test_row_fields_and_stderr_line(self):
        f = feed("nextest", NEXTEST_FLAKY)
        row = {"run_s": 10.0}
        err = io.StringIO()
        with mock.patch.dict("os.environ", {"NUCLEOS_HEAVY_FULL": "1"}), \
                mock.patch.object(sys, "stderr", err):
            heavy._log_test_facts(row, f, False)
        self.assertEqual(row["tests_flaky"], 1)
        self.assertIs(row["full"], True)
        self.assertIn("FLAKY", err.getvalue())
        self.assertIn("judge_deadline", err.getvalue())

    def test_flaky_names_are_logged_capped_at_eight(self):
        f = feed("nextest", NEXTEST_FLAKY)
        row = {"run_s": 10.0}
        with mock.patch.object(sys, "stderr", io.StringIO()):
            heavy._log_test_facts(row, f, False)
        self.assertEqual(row["tests_flaky_names"], f.flaky_names())
        self.assertIn("judge_deadline", " ".join(row["tests_flaky_names"]))

        class Many:
            def fields(self, run_s):
                return {}

            def flaky_names(self):
                return [f"t{i}" for i in range(12)]

        row = {"run_s": 1.0}
        with mock.patch.object(sys, "stderr", io.StringIO()):
            heavy._log_test_facts(row, Many(), False)
        self.assertEqual(row["tests_flaky_names"], [f"t{i}" for i in range(8)])

    def test_no_flaky_names_key_when_none(self):
        row = {"run_s": 1.0}
        heavy._log_test_facts(row, feed("go", ""), False)
        self.assertNotIn("tests_flaky_names", row)

    def test_full_false_when_the_variable_is_zero(self):
        row = {"run_s": 1.0}
        with mock.patch.dict("os.environ", {"NUCLEOS_HEAVY_FULL": "0"}):
            heavy._log_test_facts(row, feed("go", ""), False)
        self.assertIs(row["full"], False)

    def test_no_facts_leaves_the_row_alone(self):
        row = {"run_s": 1.0}
        heavy._log_test_facts(row, None, False)
        self.assertEqual(row, {"run_s": 1.0})

    def test_only_test_commands_get_facts(self):
        self.assertIsNotNone(heavy._test_facts(["cargo", "nextest", "run"]))
        self.assertIsNotNone(heavy._test_facts(["cargo", "test", "-p", "x"]))
        self.assertIsNone(heavy._test_facts(["cargo", "build"]))


if __name__ == "__main__":
    unittest.main()
