"""run_bounded.py: the broker suite's per-test time limit."""
from __future__ import annotations

import importlib.util
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
RUNNER = HERE / "run_bounded.py"
_spec = importlib.util.spec_from_file_location("heavy_bounded_under_test", HERE.parent / "heavy.py")
heavy = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(heavy)

# A test that hangs the way the gate did: its child leaves a grandchild holding the output pipe and
# exits, so the read never ends.
HANG = """
import pathlib, subprocess, sys, unittest

GRAND = "import time; time.sleep(120)"
CHILD = ("import pathlib, subprocess, sys; "
         "p = subprocess.Popen([sys.executable, '-c', %r], stdout=sys.stdout); "
         "pathlib.Path(sys.argv[1]).write_text(str(p.pid))" % GRAND)

class Hang(unittest.TestCase):
    def test_that_hangs(self):
        pid_file = pathlib.Path(__file__).with_name("grand.pid")
        subprocess.run([sys.executable, "-c", CHILD, str(pid_file)], capture_output=True)
"""


class BoundedRunnerTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory(prefix="heavy-bounded-", ignore_cleanup_errors=True)
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)

    def run_suite(self, source: str, timeout_s: str) -> subprocess.CompletedProcess:
        (self.tmp / "test_sample.py").write_text(source, encoding="utf-8")
        # A file, not a pipe: a survivor must fail the assertions below, not hang this test.
        out = self.tmp / "out.txt"
        with open(out, "w", encoding="utf-8") as f:
            cp = subprocess.run(
                [sys.executable, str(RUNNER), "-s", str(self.tmp), "-p", "test_*.py",
                 "--timeout", timeout_s],
                stdin=subprocess.DEVNULL, stdout=f, stderr=f, cwd=str(self.tmp), timeout=90)
        cp.stderr = out.read_text(encoding="utf-8", errors="replace")
        return cp

    def test_a_hung_test_is_named_dumped_killed_and_fails_the_run(self) -> None:
        cp = self.run_suite(HANG, "5")
        self.assertEqual(cp.returncode, 1, cp.stderr)
        self.assertIn("TIMEOUT: test_sample.Hang.test_that_hangs ran past 5s", cp.stderr)
        self.assertIn("in test_that_hangs", cp.stderr)
        pid = int((self.tmp / "grand.pid").read_text())
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline and heavy.is_alive(pid):
            time.sleep(0.1)
        self.assertFalse(heavy.is_alive(pid), f"the hung child (pid {pid}) survived")

    def test_tests_inside_the_limit_keep_unittests_exit_codes(self) -> None:
        body = ("import unittest\nclass T(unittest.TestCase):\n"
                "    def test_x(self):\n        self.assertTrue(%s)\n")
        self.assertEqual(self.run_suite(body % "True", "30").returncode, 0)
        cp = self.run_suite(body % "False", "30")
        self.assertEqual(cp.returncode, 1, cp.stderr)
        self.assertNotIn("TIMEOUT", cp.stderr)


if __name__ == "__main__":
    unittest.main()
