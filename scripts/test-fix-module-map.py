#!/usr/bin/env python3
"""Cover scripts/fix_module_map.py and the merge driver scripts/merge_module_map.py.

What is asserted is what a mistake would cost: a duplicate row, an unsorted row or a spec reference
reaching core/MODULE_MAP.md, and a merge driver that damages a file it should only union.

Temp repositories only.

Run:  python scripts/test-fix-module-map.py
"""

import importlib.util
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, HERE / file)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


fm = load("fix_module_map", "fix_module_map.py")

HEAD = "# Map\n\n## Module map\n\n| File | Role |\n|---|---|\n"
TAIL = "\n\n## Other\n\ntext\n"


def doc(*rows):
    return HEAD + "\n".join(rows) + TAIL


def rows_of(text):
    return [line for line in text.split("\n") if line.startswith("| `src/")]


class Normalise(unittest.TestCase):
    def test_duplicates_are_removed(self):
        text = doc("| `src/a.rs` | one |", "| `src/a.rs` | one |", "| `src/b.rs` | two |")
        self.assertEqual(rows_of(fm.fix(text)), ["| `src/a.rs` | one |", "| `src/b.rs` | two |"])

    def test_rows_are_sorted_by_path(self):
        text = doc("| `src/c.rs` | c |", "| `src/a.rs` | a |", "| `src/b.rs` | b |")
        self.assertEqual([r[3:12] for r in rows_of(fm.fix(text))], ["src/a.rs`", "src/b.rs`", "src/c.rs`"])

    def test_differing_duplicates_keep_the_longer_whatever_the_order(self):
        short, long = "| `src/a.rs` | short |", "| `src/a.rs` | a much longer description |"
        self.assertEqual(rows_of(fm.fix(doc(short, long))), [long])
        self.assertEqual(rows_of(fm.fix(doc(long, short))), [long])

    def test_text_outside_the_rows_is_untouched(self):
        fixed = fm.fix(doc("| `src/b.rs` | b |", "| `src/a.rs` | a |"))
        self.assertTrue(fixed.startswith(HEAD) and fixed.endswith(TAIL))

    def test_fix_is_idempotent(self):
        once = fm.fix(doc("| `src/b.rs` | b (spec `2026-01-01-thing`) |", "| `src/a.rs` | a |", "| `src/a.rs` | a2 |"))
        self.assertEqual(fm.fix(once), once)


class SpecRefs(unittest.TestCase):
    CASES = [
        "builds the index (spec `2026-05-01-index` section 3)",
        "see spec for details",
        "per spec browser-volante",
        "the night-jobs spec owns it",
        "rules from § 4.2",
        "step F3-3 of the plan",
        "decision D4 applies",
        "opened by S3a",
        "see docs/specs/x.md",
    ]

    def test_every_reference_shape_is_stripped(self):
        for case in self.CASES:
            with self.subTest(case=case):
                fixed = fm.fix(doc(f"| `src/a.rs` | Keeps state {case} done |"))
                row = rows_of(fixed)[0]
                self.assertTrue(row.startswith("| `src/a.rs` | Keeps state") and row.endswith("|"), row)
                for pattern in fm.SPEC_PATTERNS:
                    self.assertIsNone(pattern.search(row), (pattern.pattern, row))
                self.assertIsNone(fm.TAG.search(fm.blank_code(row)), row)

    def test_code_in_backticks_and_plain_rows_are_kept(self):
        row = "| `src/a.rs` | Holds the `F3` key and the `spec` field; routes `/api/x`. |"
        self.assertEqual(rows_of(fm.fix(doc(row))), [row])

    KEPT = [
        r"runs `find . \( -name x \)` here",
        "formats with gofmt -w . first",
        "takes the rest ... and stops",
        "calls `f()` or () with  two spaces , then ; and : too",
    ]

    def test_rows_without_a_reference_are_unchanged(self):
        for case in self.KEPT:
            with self.subTest(case=case):
                row = f"| `src/a.rs` | {case}  |"
                self.assertEqual(fm.strip_spec_refs(row), row)

    def test_only_the_removal_site_is_tidied(self):
        for case in self.KEPT:
            for ref in ("(spec `2026-01-01-x`)", "D4", "((D4))"):
                with self.subTest(case=case, ref=ref):
                    row = f"| `src/a.rs` | {case} {ref}; {case} {ref} |"
                    self.assertEqual(fm.strip_spec_refs(row), f"| `src/a.rs` | {case}; {case} |")
                    row = f"| `src/a.rs` | {ref} {case} |"
                    self.assertEqual(fm.strip_spec_refs(row), f"| `src/a.rs` | {case} |")

    def test_the_key_cell_is_never_edited(self):
        row = "| `src/s3.rs` | plain |"
        self.assertEqual(rows_of(fm.fix(doc(row))), [row])


class MergeDriver(unittest.TestCase):
    def merge(self, path, base, ours, theirs):
        with tempfile.TemporaryDirectory() as tmp:
            files = []
            for name, content in (("base", base), ("ours", ours), ("theirs", theirs)):
                file = Path(tmp) / name
                file.write_bytes(content.encode("utf-8"))
                files.append(str(file))
            subprocess.run(["git", "init", "-q", tmp], check=True)
            code = subprocess.run(
                [sys.executable, str(HERE / "merge_module_map.py"), *files, path], cwd=tmp
            ).returncode
            return code, Path(files[1]).read_bytes().decode("utf-8")

    def test_module_map_union_is_settled(self):
        base = doc("| `src/a.rs` | a |")
        ours = doc("| `src/a.rs` | a |", "| `src/z.rs` | z |")
        theirs = doc("| `src/a.rs` | a |", "| `src/m.rs` | m (spec `2026-01-01-x`) |")
        code, merged = self.merge("core/MODULE_MAP.md", base, ours, theirs)
        self.assertEqual(code, 0)
        self.assertEqual(
            rows_of(merged), ["| `src/a.rs` | a |", "| `src/m.rs` | m |", "| `src/z.rs` | z |"]
        )

    def test_other_paths_keep_the_plain_union(self):
        base, ours, theirs = "a\n", "a\nours\n", "a\ntheirs\n"
        code, merged = self.merge("core/src/route_index/generated.rs", base, ours, theirs)
        self.assertEqual(code, 0)
        self.assertEqual(sorted(merged.split()), ["a", "ours", "theirs"])


if __name__ == "__main__":
    unittest.main()
