#!/usr/bin/env python3
"""Tests for check_tests_wired.py, on a throwaway tree."""

import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_tests_wired as wired  # noqa: E402

RUNS = "def test_a():\n    pass\n\n\ntest_a()\n"
SILENT = "import sys\nsys.path.insert(0, '.')\n\n\ndef test_a():\n    assert False\n"

GATES = """\
    run "one" . "$py" scripts/test-one.py
    # run "commented" . "$py" scripts/test-commented.py
    for t in bundle/test_*.py; do
      case "${t##*/}" in
        test_bare.py) run "x" . "$py" -m pytest -q "$t" ;;
        *) run "y" . "$py" "$t" ;;
      esac
    done
    run "d" . "$py" -m unittest discover -s found -p 'test_*.py'
"""


class WiredTests(unittest.TestCase):
    def check(self, files, exceptions=None, yaml=""):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            all_files = {"scripts/gates.sh": GATES, "nucleos.tests.yaml": yaml, **files}
            for rel, text in all_files.items():
                (root / rel).parent.mkdir(parents=True, exist_ok=True)
                (root / rel).write_text(text, encoding="utf-8")
            return wired.problems(root, list(files), exceptions or {})

    def test_every_way_of_running_counts(self):
        files = {"scripts/test-one.py": RUNS, "bundle/test_two.py": RUNS,
                 "bundle/test_bare.py": SILENT, "found/test_three.py": SILENT,
                 "y/test_four.py": RUNS}
        self.assertEqual(self.check(files, yaml="      command: python y/test_four.py\n"), [])

    def test_an_unrun_file_fails(self):
        for rel in ("scripts/test-commented.py", "x/test_lost.py", "found/sub/test_deep.py"):
            with self.subTest(rel=rel):
                [problem] = self.check({rel: RUNS})
                self.assertIn("no gate runs it", problem)

    def test_a_script_that_calls_nothing_fails(self):
        [problem] = self.check({"bundle/test_two.py": SILENT})
        self.assertIn("calls none of its tests", problem)

    def test_exceptions_must_be_live(self):
        self.assertEqual(self.check({"x/test_lost.py": RUNS}, {"x/test_lost.py": "why"}), [])
        [gone] = self.check({}, {"x/test_lost.py": "why"})
        self.assertIn("not tracked", gone)
        [run] = self.check({"scripts/test-one.py": RUNS}, {"scripts/test-one.py": "why"})
        self.assertIn("a gate runs it", run)


if __name__ == "__main__":
    unittest.main()
