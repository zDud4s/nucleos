#!/usr/bin/env python3
"""The pre-commit hook written by scripts/install-hooks.sh runs the cheap Python gates.

The hook text is taken from install-hooks.sh (`.githooks/` itself is gitignored) and run with a POSIX
shell inside a temp repository: Git Bash on Windows (never WSL), `sh` elsewhere. Asserted: a clean
tree commits, a stale or missing module map row blocks the commit with the Rust-style message, and a
checkout without the scripts (or a failing script) behaves as documented.

Run:  python scripts/tests/test_precommit_hook.py
"""

import os
import re
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent.parent
ROOT = SCRIPTS.parent
CONFLICT_BLOCK = "<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> master\n"


def hook_text():
    text = (SCRIPTS / "install-hooks.sh").read_text(encoding="utf-8")
    match = re.search(r'cat > "\$target/pre-commit" <<\'HOOK_EOF\'\n(.*?)\nHOOK_EOF\n', text, re.S)
    assert match, "pre-commit heredoc not found in scripts/install-hooks.sh"
    return match.group(1) + "\n"


def posix_shell():
    candidates = [r"C:\Program Files\Git\bin\bash.exe", r"C:\Program Files (x86)\Git\bin\bash.exe"]
    if os.name == "nt":
        for candidate in candidates:
            if Path(candidate).is_file():
                return candidate
        return None
    return shutil.which("sh")


SHELL = posix_shell()


def git(repo, *args):
    subprocess.run(["git", "-C", str(repo), *args], check=True, capture_output=True)


class Fixture:
    def __init__(self, with_scripts=True, rows="main.rs", files=("main.rs",)):
        self.tmp = tempfile.TemporaryDirectory()
        self.repo = Path(self.tmp.name)
        git(self.repo, "init", "-q")
        git(self.repo, "config", "user.email", "t@example.com")
        git(self.repo, "config", "user.name", "t")
        (self.repo / "core" / "src").mkdir(parents=True)
        for name in files:
            (self.repo / "core" / "src" / name).write_text("fn main() {}\n", encoding="utf-8")
        body = "\n".join(f"| `{key}` | role |" for key in rows.split(",") if key)
        (self.repo / "core" / "MODULE_MAP.md").write_text(
            f"# Map\n\n## Module map\n\n| File | Role |\n|---|---|\n{body}\n", encoding="utf-8"
        )
        if with_scripts:
            (self.repo / "scripts").mkdir()
            for name in ("module_map_check.py", "comment_history.py", "comment-history-baseline.json"):
                shutil.copy(SCRIPTS / name, self.repo / "scripts" / name)
        self.hook = self.repo / "pre-commit"
        self.hook.write_bytes(hook_text().encode("utf-8"))
        git(self.repo, "add", "-A")

    def run(self):
        proc = subprocess.run(
            [SHELL, str(self.hook)], cwd=self.repo, capture_output=True, text=True, timeout=120
        )
        return proc.returncode, proc.stderr

    def close(self):
        self.tmp.cleanup()


@unittest.skipUnless(SHELL, "no POSIX shell (Git Bash / sh) available")
class Hook(unittest.TestCase):
    def fixture(self, **kwargs):
        fx = Fixture(**kwargs)
        self.addCleanup(fx.close)
        return fx

    def test_names_both_gates_and_probes_both_interpreters(self):
        text = hook_text()
        for needle in ("comment_history.py", "module_map_check.py", "python3", "python", '-c ""'):
            self.assertIn(needle, text)

    def test_hook_text_is_valid_sh_syntax(self):
        fx = self.fixture()
        proc = subprocess.run([SHELL, "-n", str(fx.hook)], capture_output=True, text=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)

    def test_a_consistent_tree_passes(self):
        code, err = self.fixture().run()
        self.assertEqual(code, 0, err)

    def test_a_missing_row_blocks_with_the_rust_style_message(self):
        code, err = self.fixture(rows="", files=("main.rs",)).run()
        self.assertEqual(code, 1)
        self.assertIn('on disk but not in the map: ["main.rs"]', err)
        self.assertIn("module_map_check.py failed", err)

    def test_a_stale_row_blocks_with_the_rust_style_message(self):
        code, err = self.fixture(rows="main.rs,gone.rs").run()
        self.assertEqual(code, 1)
        self.assertIn('in the map but not on disk: ["gone.rs"]', err)

    def test_a_staged_column_zero_conflict_block_is_refused(self):
        fx = self.fixture()
        (fx.repo / "bad.txt").write_text(CONFLICT_BLOCK, encoding="utf-8")
        git(fx.repo, "add", "bad.txt")
        code, err = fx.run()
        self.assertEqual(code, 1, err)
        self.assertIn("unresolved conflict markers", err)
        self.assertIn("bad.txt", err)

    def test_indented_markers_and_a_lone_underline_pass(self):
        fx = self.fixture()
        indented = "".join(f"    {line}\n" for line in CONFLICT_BLOCK.splitlines())
        (fx.repo / "ok.txt").write_text(indented + "Title\n=======\n", encoding="utf-8")
        git(fx.repo, "add", "ok.txt")
        code, err = fx.run()
        self.assertEqual(code, 0, err)

    def test_a_checkout_without_the_scripts_is_not_blocked(self):
        code, err = self.fixture(with_scripts=False, rows="").run()
        self.assertEqual(code, 0, err)


if __name__ == "__main__":
    unittest.main()
