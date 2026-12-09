#!/usr/bin/env python3
"""Redundant-green detection of scripts/heavy_reuse_report.py on small synthetic log.jsonl files.

unittest classes, so both the broker gate's `unittest discover` and pytest run them.
"""

from __future__ import annotations

import io
import json
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
import heavy_reuse_report as rep  # noqa: E402

WT_A = "C:\\Projects\\nucleos\\.claude\\worktrees\\a"
WT_B = "C:\\Projects\\nucleos\\.claude\\worktrees\\b"
WT_POST = "C:\\Users\\x\\.nucleos\\worktrees\\postgate-123"
NEXTEST = ["cargo", "nextest", "run", "-p", "nucleos-core", "--max-fail=1"]
CLIPPY = ["cargo", "clippy", "-p", "nucleos-core", "--all-targets", "--", "-D", "warnings"]


def row(minute: int, argv, *, exit_code=0, state="s1", cache="miss_src", wt=WT_A,
        run_s=60.0, agent=None) -> dict:
    """One broker row that starts at 10:<minute>:00 and ends one minute later."""
    r = {"v": 1, "ts": f"2026-12-01T10:{minute:02d}:00+0000",
         "end": f"2026-12-01T10:{minute + 1:02d}:00+0000", "worktree": wt, "agent": agent,
         "argv": list(argv), "exit": exit_code, "run_s": run_s}
    if cache is not None:
        r["cache"] = cache
    if state is not None:
        r["src_state"] = state
    return r


def analyze(rows):
    return rep.analyze(rows)


class RedundantGreen(unittest.TestCase):
    def test_second_green_on_same_state_is_redundant(self):
        out = analyze([row(0, NEXTEST), row(5, NEXTEST, cache="skip_failfirst", run_s=30.0)])
        n = out["nextest"]
        self.assertEqual(n["total"]["jobs"], 2)
        self.assertEqual(n["redundant"]["jobs"], 1)
        self.assertAlmostEqual(n["redundant"]["run_s"], 30.0)
        self.assertAlmostEqual(n["redundant"]["wall_s"], 60.0)
        self.assertEqual(n["redundant_by_cache"]["skip_failfirst"]["jobs"], 1)
        self.assertEqual(n["redundant_same_worktree"]["jobs"], 1)
        self.assertEqual(out["clippy"]["total"]["jobs"], 0)

    def test_red_earlier_run_is_not_green(self):
        out = analyze([row(0, NEXTEST, exit_code=1), row(5, NEXTEST)])
        self.assertEqual(out["nextest"]["redundant"]["jobs"], 0)

    def test_different_command_is_not_counted(self):
        other = ["cargo", "nextest", "run", "-p", "nucleos-app", "--max-fail=1"]
        out = analyze([row(0, NEXTEST), row(5, other)])
        self.assertEqual(out["nextest"]["redundant"]["jobs"], 0)

    def test_different_state_is_not_counted(self):
        out = analyze([row(0, CLIPPY), row(5, CLIPPY, state="s2")])
        self.assertEqual(out["clippy"]["redundant"]["jobs"], 0)

    def test_families_are_separate(self):
        out = analyze([row(0, CLIPPY), row(5, NEXTEST)])
        self.assertEqual(out["clippy"]["redundant"]["jobs"], 0)
        self.assertEqual(out["nextest"]["redundant"]["jobs"], 0)

    def test_overlapping_run_is_not_redundant(self):
        # The green ends at 10:01; a run that starts at 10:00:30 could not have reused it.
        a = row(0, NEXTEST)
        b = row(0, NEXTEST)
        b["ts"] = "2026-12-01T10:00:30+0000"
        self.assertEqual(analyze([a, b])["nextest"]["redundant"]["jobs"], 0)

    def test_target_dir_is_ignored_but_reported(self):
        a = NEXTEST[:3] + ["--target-dir", "C:\\warm\\aaa\\target"] + NEXTEST[3:]
        b = NEXTEST[:3] + ["--target-dir", "C:\\warm\\bbb\\target"] + NEXTEST[3:]
        out = analyze([row(0, a), row(5, b, wt=WT_B, cache="miss_none")])
        n = out["nextest"]
        self.assertEqual(n["redundant"]["jobs"], 1)
        self.assertEqual(n["redundant_argv_differs"]["jobs"], 1)
        self.assertEqual(n["redundant_other_worktree"]["jobs"], 1)
        self.assertEqual(n["redundant_by_cache"]["miss_none"]["jobs"], 1)

    def test_cache_hit_is_not_a_redundant_run(self):
        out = analyze([row(0, CLIPPY), row(5, CLIPPY, cache="hit")])
        c = out["clippy"]
        self.assertEqual(c["hits"], 1)
        self.assertEqual(c["redundant"]["jobs"], 0)

    def test_final_gate_and_verify_unit_breakdown(self):
        out = analyze([row(0, NEXTEST),
                       row(5, NEXTEST, wt=WT_POST, cache="skip_full"),
                       row(10, NEXTEST, agent="verify-unit-42"),
                       row(15, NEXTEST, cache=None)])
        n = out["nextest"]
        self.assertEqual(n["redundant"]["jobs"], 3)
        self.assertEqual(n["redundant_final_gate"]["jobs"], 1)
        self.assertEqual(n["redundant_by_cache_final_gate"]["skip_full"]["jobs"], 1)
        self.assertEqual(n["redundant_verify_unit_agent"]["jobs"], 1)
        self.assertEqual(n["redundant_by_cache"]["absent"]["jobs"], 1)

    def test_row_without_state_is_not_judged(self):
        out = analyze([row(0, NEXTEST, state=None), row(5, NEXTEST, state=None)])
        self.assertEqual(out["nextest"]["no_src_state"], 2)
        self.assertEqual(out["nextest"]["redundant"]["jobs"], 0)

    def test_toolchain_digest_splits_the_key_when_logged(self):
        a, b = row(0, NEXTEST), row(5, NEXTEST)
        a["toolchain_digest"], b["toolchain_digest"] = "t1", "t2"
        self.assertEqual(analyze([a, b])["nextest"]["redundant"]["jobs"], 0)

    def test_exe_suffix_and_order_in_file(self):
        later = row(5, ["C:/bin/cargo.exe"] + NEXTEST[1:])
        # Logged out of order (rows are written at the end of a run): sorted by start.
        out = analyze([later, row(0, NEXTEST)])
        self.assertEqual(out["nextest"]["redundant"]["jobs"], 1)


class Cli(unittest.TestCase):
    def test_main_reads_a_file_and_skips_garbage(self):
        with tempfile.TemporaryDirectory() as d:
            p = Path(d) / "log.jsonl"
            lines = [json.dumps(row(0, NEXTEST)), "not json", "",
                     json.dumps(row(5, NEXTEST, cache="skip_failfirst"))]
            p.write_text("\n".join(lines) + "\n", encoding="utf-8")
            buf = io.StringIO()
            with redirect_stdout(buf):
                code = rep.main([str(p), "--json"])
            self.assertEqual(code, 0)
            data = json.loads(buf.getvalue())
            self.assertEqual(data["nextest"]["redundant"]["jobs"], 1)
            buf = io.StringIO()
            with redirect_stdout(buf):
                self.assertEqual(rep.main([str(p)]), 0)
            self.assertIn("REDUNDANT", buf.getvalue())
            self.assertIn("skip_failfirst", buf.getvalue())

    def test_missing_log_is_an_error(self):
        with tempfile.TemporaryDirectory() as d:
            self.assertEqual(rep.main([str(Path(d) / "none.jsonl")]), 1)


if __name__ == "__main__":
    unittest.main()
