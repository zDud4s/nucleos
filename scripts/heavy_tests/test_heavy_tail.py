#!/usr/bin/env python3
"""Every job the broker runs leaves the end of its output in `<state dir>/tails/`, bounded in
lines and bytes, named in its log.jsonl row, and pruned by count and age."""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(SCRIPTS))
sys.path.insert(0, str(SCRIPTS / "heavy_tests"))
import heavy  # noqa: E402
from test_heavy_runtime import HEAVY, ROOT, clean_env, read_log  # noqa: E402


class TailBoundsTests(unittest.TestCase):
    def test_only_the_last_lines_are_kept(self) -> None:
        tail = heavy.OutputTail()
        for i in range(1000):
            tail.feed(b"line %d\n" % i)
        lines = tail.data().splitlines()
        self.assertEqual(len(lines), heavy.TAIL_MAX_LINES)
        self.assertEqual(lines[0], b"line %d" % (1000 - heavy.TAIL_MAX_LINES))
        self.assertEqual(lines[-1], b"line 999")

    def test_bytes_are_bounded_across_lines(self) -> None:
        tail = heavy.OutputTail()
        for _ in range(100):
            tail.feed(b"x" * 4096 + b"\n")
        self.assertLessEqual(len(tail.data()), heavy.TAIL_MAX_BYTES)
        self.assertTrue(tail.data().endswith(b"x\n"))

    def test_one_huge_line_keeps_its_end(self) -> None:
        tail = heavy.OutputTail()
        tail.feed(b"a" * (heavy.TAIL_MAX_BYTES * 3) + b"END\n")
        self.assertEqual(len(tail.data()), heavy.TAIL_MAX_BYTES)
        self.assertTrue(tail.data().endswith(b"END\n"))

    def test_progress_bar_redraws_are_left_out(self) -> None:
        tail = heavy.OutputTail()
        tail.feed(b"real\r\n")
        tail.feed(b"Building [==> ] 1/2\r")
        self.assertEqual(tail.data(), b"real\r\n")


class TailFileTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.mkdtemp(prefix="heavy-tail-")
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.tails = Path(self.tmp) / heavy.TAIL_DIR_NAME

    def _plant(self, name: str, age_s: float) -> Path:
        self.tails.mkdir(parents=True, exist_ok=True)
        f = self.tails / name
        f.write_bytes(b"old\n")
        t = time.time() - age_s
        os.utime(f, (t, t))
        return f

    def test_save_writes_a_new_file_each_time(self) -> None:
        tail = heavy.OutputTail()
        tail.feed(b"hello\n")
        first, second = tail.save(self.tmp), tail.save(self.tmp)
        self.assertNotEqual(first, second)
        self.assertEqual(Path(first).parent, self.tails.absolute())
        self.assertEqual(Path(first).read_bytes(), b"hello\n")

    def test_files_past_the_age_limit_are_pruned(self) -> None:
        old = self._plant("old.log", heavy.TAIL_KEEP_S + 60)
        fresh = self._plant("fresh.log", 60)
        saved = heavy.OutputTail().save(self.tmp)
        self.assertFalse(old.exists())
        self.assertTrue(fresh.exists())
        self.assertTrue(Path(saved).exists())

    def test_the_oldest_files_beyond_the_count_are_pruned(self) -> None:
        planted = [self._plant(f"{i:04d}.log", 1000 - i) for i in range(heavy.TAIL_KEEP_FILES + 5)]
        saved = heavy.OutputTail().save(self.tmp)
        left = list(self.tails.glob("*.log"))
        self.assertEqual(len(left), heavy.TAIL_KEEP_FILES)
        self.assertIn(Path(saved).name, [f.name for f in left])
        self.assertEqual([f.exists() for f in planted[:7]], [False] * 6 + [True])

    def test_an_unwritable_state_dir_is_swallowed(self) -> None:
        blocker = Path(self.tmp) / "file"
        blocker.write_text("x")
        self.assertIsNone(heavy.OutputTail().save(blocker))


class BrokerTailTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.mkdtemp(prefix="heavy-tail-run-")
        self.state = str(Path(self.tmp) / "state")
        self.addCleanup(shutil.rmtree, self.tmp, True)

    def _run(self, code: str) -> subprocess.CompletedProcess:
        return subprocess.run(
            [sys.executable, str(HEAVY), "--kind", "node", "--", sys.executable, "-c", code],
            env=clean_env(self.state), capture_output=True, timeout=60, cwd=str(ROOT),
        )

    def test_the_log_row_names_a_tail_with_both_streams(self) -> None:
        cp = self._run(
            "import sys, time\n"
            "for i in range(500): print('out', i)\n"
            "sys.stdout.flush()\n"
            # Two threads pump the two streams: let stdout drain so stderr really comes last.
            "time.sleep(1)\n"
            "print('to-stderr', file=sys.stderr)\n"
            "sys.exit(3)\n"
        )
        self.assertEqual(cp.returncode, 3, cp.stderr)
        # The caller still gets everything, not only the tail.
        self.assertEqual(cp.stdout.split(), b" ".join(b"out %d" % i for i in range(500)).split())
        self.assertIn(b"to-stderr", cp.stderr)
        row = read_log(self.state)[-1]
        path = Path(row["output_tail"])
        self.assertEqual(path.parent.resolve(), (Path(self.state) / "tails").resolve())
        data = path.read_bytes()
        self.assertIn(b"out 499", data)
        self.assertIn(b"to-stderr", data)
        self.assertNotIn(b"out 0\n", data.replace(b"\r\n", b"\n"))
        self.assertLessEqual(len(data.splitlines()), heavy.TAIL_MAX_LINES)

    def test_a_tail_that_cannot_be_written_leaves_the_exit_code_alone(self) -> None:
        Path(self.state).mkdir(parents=True)
        (Path(self.state) / "tails").write_text("not a directory")
        cp = self._run("print('hi')")
        self.assertEqual(cp.returncode, 0, cp.stderr)
        self.assertIn(b"hi", cp.stdout)
        self.assertNotIn("output_tail", read_log(self.state)[-1])


if __name__ == "__main__":
    unittest.main()
