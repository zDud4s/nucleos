#!/usr/bin/env python3
"""Parity of scripts/module_map_check.py with core/tests/module_map.rs and scripts/check_invariants.py.

Asserted: the check passes on the current tree, flags a missing row and a stale row the way the Rust
test does (same two-line message), ignores a row outside `## Module map`, scans crate roots with
their `crates/<name>/src/` prefix, and the Rust test still carries the rules this mirrors.

Temp trees only (plus a read-only look at the real one).

Run:  python scripts/tests/test_module_map_check.py
"""

import importlib.util
import io
import tempfile
import unittest
from contextlib import redirect_stderr
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent.parent
ROOT = SCRIPTS.parent


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / file)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


mm = load("module_map_check", "module_map_check.py")
ci = load("check_invariants", "check_invariants.py")

MAP = "# Map\n\n## Module map\n\n| File | Role |\n|---|---|\n{rows}\n\n## Other\n\n{other}\n"


def tree(files, rows, other=""):
    """A temp `core/` with `files` (paths from core/) and a map holding `rows` (keys)."""
    tmp = tempfile.TemporaryDirectory()
    core = Path(tmp.name) / "core"
    for name in files:
        path = core / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("", encoding="utf-8")
    body = "\n".join(f"| `{key}` | role |" for key in rows)
    (core / "MODULE_MAP.md").write_text(MAP.format(rows=body, other=other), encoding="utf-8")
    return tmp, Path(tmp.name)


def run(root):
    err = io.StringIO()
    with redirect_stderr(err):
        code = mm.main(root)
    return code, err.getvalue()


class RealTree(unittest.TestCase):
    def test_passes_on_the_current_tree(self):
        code, err = run(ROOT)
        self.assertEqual(code, 0, err)

    def test_agrees_with_check_invariants_on_the_current_tree(self):
        core = ROOT / "core"
        missing, stale = mm.check(core)
        shared = [p for p in ci.module_map_problems(core) if "has no row" in p or "no such file" in p]
        self.assertEqual((missing, stale, shared), ([], [], []))


class Flags(unittest.TestCase):
    def test_a_missing_row_is_flagged_like_the_rust_test(self):
        tmp, root = tree(["src/main.rs", "src/new.rs"], ["main.rs"])
        with tmp:
            code, err = run(root)
        self.assertEqual(code, 1)
        self.assertIn('on disk but not in the map: ["new.rs"]\nin the map but not on disk: []', err)

    def test_a_stale_row_is_flagged_like_the_rust_test(self):
        tmp, root = tree(["src/main.rs"], ["main.rs", "gone.rs"])
        with tmp:
            code, err = run(root)
        self.assertEqual(code, 1)
        self.assertIn('on disk but not in the map: []\nin the map but not on disk: ["gone.rs"]', err)

    def test_both_lists_are_sorted_and_agree_with_check_invariants(self):
        tmp, root = tree(["src/b.rs", "src/a/z.rs"], ["old.rs", "b.rs"])
        with tmp:
            missing, stale = mm.check(root / "core")
            problems = ci.module_map_problems(root / "core")
        self.assertEqual((missing, stale), (["a/z.rs"], ["old.rs"]))
        self.assertTrue(any("a/z.rs" in p and "has no row" in p for p in problems))
        self.assertTrue(any("old.rs" in p and "no such file" in p for p in problems))

    def test_a_clean_tree_passes(self):
        tmp, root = tree(["src/main.rs", "src/x/mod.rs"], ["main.rs", "x/mod.rs"])
        with tmp:
            self.assertEqual(run(root), (0, ""))


class Rules(unittest.TestCase):
    def test_a_row_outside_the_module_map_section_cannot_vouch(self):
        tmp, root = tree(["src/main.rs", "src/extra.rs"], ["main.rs"], other="| `extra.rs` | later section |")
        with tmp:
            missing, _ = mm.check(root / "core")
        self.assertEqual(missing, ["extra.rs"])

    def test_nested_files_are_found_at_any_depth(self):
        tmp, root = tree(["src/a/b/c.rs"], [])
        with tmp:
            missing, _ = mm.check(root / "core")
        self.assertEqual(missing, ["a/b/c.rs"])

    def test_crate_roots_carry_their_prefix_and_non_rs_files_are_ignored(self):
        tmp, root = tree(
            ["src/main.rs", "crates/nucleos-base/src/lib.rs", "crates/nucleos-base/src/notes.txt"],
            ["main.rs"],
        )
        with tmp:
            missing, _ = mm.check(root / "core")
        self.assertEqual(missing, ["crates/nucleos-base/src/lib.rs"])

    def test_a_missing_map_fails_loudly(self):
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "core" / "src").mkdir(parents=True)
            code, err = run(Path(tmp))
        self.assertEqual(code, 1)
        self.assertIn("module map should be readable", err)

    def test_message_matches_rust_debug_formatting(self):
        self.assertEqual(
            mm.message(["a.rs", "b/c.rs"], []),
            'on disk but not in the map: ["a.rs", "b/c.rs"]\nin the map but not on disk: []',
        )


class RustTestStillSaysWhatThisMirrors(unittest.TestCase):
    def test_the_rust_test_carries_the_mirrored_rules(self):
        text = (ROOT / "core" / "tests" / "module_map.rs").read_text(encoding="utf-8")
        for needle in (
            'heading.starts_with("Module map")',
            'strip_prefix("| `")',
            'split_once("` |")',
            'ends_with(".rs")',
            'format!("crates/{name}/src/")',
            "on disk but not in the map: {on_disk_not_in_map:?}",
            "in the map but not on disk: {in_map_not_on_disk:?}",
        ):
            self.assertIn(needle, text, f"core/tests/module_map.rs changed: update scripts/module_map_check.py ({needle})")


if __name__ == "__main__":
    unittest.main()
