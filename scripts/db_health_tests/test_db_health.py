"""Tests for scripts/db_health.py over small synthetic log fixtures."""

from __future__ import annotations

import contextlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import db_health  # noqa: E402


def slow(ts, sql, secs):
    return (f'{ts}Z  WARN sqlx::query: slow statement: execution time exceeded alert threshold '
            f'summary="x" db.statement="\\n\\n{sql}\\n" rows_affected=0 rows_returned=1 '
            f'elapsed={secs}s elapsed_secs={secs} slow_threshold=1s')


LOCKED = "{}Z  WARN nucleos_core::x: failed error=error returned from database: (code: 5) database is locked"


def write_logs(lines_by_file):
    d = tempfile.TemporaryDirectory()
    for name, lines in lines_by_file.items():
        (Path(d.name) / name).write_text("\n".join(lines) + "\n", encoding="utf-8")
    return d


class DbHealthTests(unittest.TestCase):
    def test_normalize_strips_literals(self):
        a = db_health.normalize("SELECT * FROM runs WHERE id = 'abc' AND n = 5")
        b = db_health.normalize("SELECT  *  FROM runs\\n WHERE id = 'zzz' AND n = 9")
        self.assertEqual(a, b)
        self.assertLessEqual(len(a), db_health.SHAPE_LEN)

    def test_daily_counts_shapes_and_stall(self):
        lines = [LOCKED.format("2026-12-11T10:00:00.1")] * 2
        lines += [slow(f"2026-12-12T17:55:{i:02d}.1", "SELECT 1 FROM runs WHERE id = %d" % i, 120.5) for i in range(12)]
        lines += [slow("2026-12-12T18:00:00.1", "SELECT 2 FROM feed", 1.5), "garbage line", ""]
        with write_logs({"nucleos-core.log": lines}) as d:
            r = db_health.summarize(db_health.load(Path(d)), None)
        d11, d12 = r["days"]["2026-12-11"], r["days"]["2026-12-12"]
        self.assertEqual(d11["locked"], 2)
        self.assertEqual(d12["slow_count"], 13)
        self.assertEqual(d12["slow_max_s"], 120.5)
        self.assertEqual(d12["top_by_count"][0]["count"], 12)
        self.assertEqual(d12["stalls"], [{"minute": "17:55", "slow_statements": 12}])

    def test_targets_fail_and_pass(self):
        lines = [LOCKED.format("2026-12-12T10:00:00.1")] * 6 + [slow("2026-12-12T10:00:00.1", "SELECT 1", 11)]
        with write_logs({"nucleos-core.log": lines}) as d:
            r = db_health.summarize(db_health.load(Path(d)), None)
        st = {t["target"]: t["status"] for t in r["targets"]}
        self.assertEqual(st["database is locked <= 5/day"], "FAIL")
        self.assertEqual(st["no statement > 10s"], "FAIL")
        self.assertEqual(st["slow statements (>1s) <= 50/day"], "PASS")
        with write_logs({"nucleos-core.log": [LOCKED.format("2026-12-12T10:00:00.1")]}) as d:
            r = db_health.summarize(db_health.load(Path(d)), None)
        self.assertFalse(any(t["status"] == "FAIL" for t in r["targets"]))

    def test_new_rust_lines_and_days_window(self):
        lines = [
            '2026-12-12T10:00:00.1Z  WARN nucleos_core::storage: write lock held caller="runs::set_fill" held_ms=450',
            '2026-12-12T10:00:01.1Z  WARN nucleos_core::storage: write lock held caller=feed::ingest held_ms=12',
            "2026-12-12T10:01:00.1Z  INFO nucleos_core::storage: wal checkpoint done duration_ms=30",
            "2026-12-12T10:02:00.1Z  INFO nucleos_core::storage: db sample page_count=1000 freelist_count=7",
            LOCKED.format("2026-12-01T10:00:00.1"),
        ]
        with write_logs({"nucleos-core.2026-12-12.log": lines}) as d:
            r = db_health.summarize(db_health.load(Path(d)), 2)
        self.assertNotIn("2026-12-01", r["days"])
        day = r["days"]["2026-12-12"]
        self.assertEqual(day["hold_count"], 2)
        self.assertEqual(day["hold_top_callers"][0]["caller"], "runs::set_fill")
        self.assertEqual(day["checkpoints"], 1)
        self.assertEqual(day["db_sample"], {"page_count": 1000, "freelist": 7})
        hold = [t for t in r["targets"] if t["target"].startswith("write lock")][0]
        self.assertEqual(hold["status"], "FAIL")

    def test_cli_json_and_exit_code(self):
        with write_logs({"nucleos-core.log": [LOCKED.format("2026-12-12T10:00:00.1")] * 9}) as d:
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                rc = db_health.main([d, "--json"])
            self.assertEqual(rc, 1)
            self.assertEqual(json.loads(out.getvalue())["days"]["2026-12-12"]["locked"], 9)
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                db_health.main([d])
            self.assertIn("FAIL", out.getvalue())

    def test_percentile(self):
        self.assertEqual(db_health.percentile([], 0.99), 0.0)
        self.assertEqual(db_health.percentile(list(range(1, 101)), 0.99), 99)


if __name__ == "__main__":
    unittest.main()
