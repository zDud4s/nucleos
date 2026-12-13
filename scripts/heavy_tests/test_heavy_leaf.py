#!/usr/bin/env python3
"""The leaf limits of the heavy broker (`scripts/heavy_leaf.py`): 2 `cargo check` per leaf agent
and no tests. Hermetic: state lives in a temp dir and nothing is compiled."""

from __future__ import annotations

import contextlib
import importlib.util
import io
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent.parent
HEAVY = SCRIPTS / "heavy.py"
sys.path.insert(0, str(SCRIPTS))


def load_leaf():
    spec = importlib.util.spec_from_file_location("heavy_leaf_under_test", SCRIPTS / "heavy_leaf.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


CHECK = ["cargo", "check", "-p", "nucleos", "--tests"]
ENV_KEYS = ("NUCLEOS_HEAVY", "NUCLEOS_HEAVY_TOKEN")


class LeafLimitTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)
        self.saved = {k: os.environ.pop(k, None) for k in ENV_KEYS}
        self.leaf = load_leaf()
        self.ran = 0

    def tearDown(self):
        for k, v in self.saved.items():
            if v is not None:
                os.environ[k] = v
        self.tmp.cleanup()

    def gate(self, argv, agent="leaf-a", code=0, directory=None):
        def run():
            self.ran += 1
            return code

        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            got = self.leaf.gate(agent, argv, lambda: directory or self.dir, run)
        return got, err.getvalue()

    def test_the_third_check_is_refused(self):
        self.assertEqual(self.gate(CHECK)[0], 0)
        self.assertEqual(self.gate(CHECK, code=101)[0], 101)
        got, err = self.gate(CHECK)
        self.assertEqual(got, self.leaf.EXIT_LEAF_REFUSED)
        self.assertNotIn(got, (0, 75))
        self.assertIn("S2", err)
        self.assertIn("limit of 2 checks per leaf is spent", err)
        self.assertEqual(self.ran, 2)

    def test_fmt_and_invariants_are_not_counted(self):
        for _ in range(3):
            self.assertEqual(self.gate(["cargo", "fmt", "-p", "nucleos"])[0], 0)
            self.assertEqual(self.gate(["python", "scripts/check_invariants.py"])[0], 0)
        self.assertEqual(self.gate(CHECK)[0], 0)
        self.assertEqual(self.gate(CHECK)[0], 0)
        self.assertEqual(self.ran, 8)

    def test_a_check_the_broker_never_ran_is_given_back(self):
        for code in (75, 71, 75):
            self.assertEqual(self.gate(CHECK, code=code)[0], code)
        self.assertEqual(self.gate(CHECK)[0], 0)
        self.assertEqual(self.gate(CHECK)[0], 0)
        self.assertEqual(self.gate(CHECK)[0], self.leaf.EXIT_LEAF_REFUSED)

    def test_other_agents_are_unaffected(self):
        self.gate(CHECK)
        self.gate(CHECK)
        self.assertEqual(self.gate(CHECK, agent="leaf-b")[0], 0)
        for agent in ("gate", "main", None):
            for _ in range(3):
                self.assertEqual(self.gate(CHECK, agent=agent)[0], 0)
            self.assertEqual(self.gate(["cargo", "test"], agent=agent)[0], 0)

    def test_tests_are_refused_with_the_s4_text(self):
        for argv in (["cargo", "test"], ["cargo", "t", "-p", "nucleos"],
                     ["cargo", "+nightly", "test"], ["cargo", "nextest", "run"],
                     ["bash", "-c", "cargo test"]):
            got, err = self.gate(argv)
            self.assertEqual(got, self.leaf.EXIT_LEAF_REFUSED, argv)
            self.assertIn("S4: a leaf does not run tests; the gate proves RED/GREEN", err)
            self.assertIn("`red_expected: [...]`", err)
        self.assertEqual(self.ran, 0)

    def test_an_io_error_fails_open(self):
        not_a_dir = self.dir / "file"
        not_a_dir.write_text("x", encoding="utf-8")
        for _ in range(3):
            self.assertEqual(self.gate(CHECK, directory=not_a_dir)[0], 0)
        self.assertEqual(self.ran, 3)

    def test_the_broker_refuses_a_leaf_test_before_queueing(self):
        env = dict(os.environ, NUCLEOS_HEAVY_DIR=str(self.dir), NUCLEOS_HEAVY_LOCAL="1")
        env.pop("NUCLEOS_HEAVY_HELD", None)
        out = subprocess.run(
            [sys.executable, str(HEAVY), "--agent", "leaf-z", "--", "cargo", "test"],
            env=env, capture_output=True, text=True, timeout=60)
        self.assertEqual(out.returncode, self.leaf.EXIT_LEAF_REFUSED, out.stderr)
        self.assertIn("S4:", out.stderr)
        self.assertFalse((self.dir / "queue").exists())


if __name__ == "__main__":
    unittest.main()
