#!/usr/bin/env python3
"""Cover `scripts/docs_refs.py`: backticked paths and identifiers in the docs pages must exist.

Hermetic: every case runs on a throwaway tree (no git needed; the script falls back to the disk).

Run:  python scripts/test-docs-refs.py
"""

import contextlib
import importlib.util
import io
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "docs_refs.py"
spec = importlib.util.spec_from_file_location("docs_refs", SCRIPT)
dr = importlib.util.module_from_spec(spec)
spec.loader.exec_module(dr)

FENCE = "`" * 3


class Spans(unittest.TestCase):
    def test_backticked_spans_outside_fences(self):
        text = f"a `one` b `two/x.rs`\n{FENCE}sh\n`hidden`\n{FENCE}\nc `three`\n"
        self.assertEqual(dr.references(text), ["one", "two/x.rs", "three"])

    def test_uncheckable_spans(self):
        for span in ["cargo test -p x", "--flag", "key: value", "A=b", "a:b"]:
            self.assertFalse(dr.is_checkable(span), span)
        self.assertTrue(dr.is_checkable("core/src/a.rs"))

    def test_classify(self):
        self.assertEqual(dr.classify("core/src"), "path")
        self.assertEqual(dr.classify("a.md"), "path")
        self.assertEqual(dr.classify("my_fn"), "ident")
        self.assertEqual(dr.classify("Widget"), "ident")
        self.assertIsNone(dr.classify("word"))  # no underscore or capital
        self.assertIsNone(dr.classify("Ab"))  # too short
        self.assertIsNone(dr.classify("1_x"))


class Problems(unittest.TestCase):
    def tree(self, pages, files=None):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        for name, text in {**(files or {}), **pages}.items():
            path = root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text, encoding="utf-8")
        return root

    def run_on(self, pages, files=None):
        root = self.tree(pages, files)
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            found = dr.problems(root, doc_dirs=("docs/use",), extra=())
        return found, out.getvalue()

    def test_existing_and_missing_paths(self):
        found, _ = self.run_on(
            {"docs/use/p.md": "`core/src/a.rs` and `core/src/gone.rs`\n"},
            {"core/src/a.rs": "fn x() {}\n"},
        )
        self.assertEqual(len(found), 1, found)
        self.assertIn("core/src/gone.rs", found[0])

    def test_identifiers_in_rust_go_and_ts(self):
        files = {
            "core/src/a.rs": "pub fn rust_fn() {}\npub struct RustType;\nconst RUST_CONST: u8 = 1;\n",
            "sidecars/x/main.go": "func GoFunc() {}\n",
            "shell/src/a.ts": "export function tsFunc_x() {}\n",
        }
        page = "`rust_fn` `RustType` `RUST_CONST` `GoFunc` `tsFunc_x`\n"
        found, _ = self.run_on({"docs/use/p.md": page}, files)
        self.assertEqual(found, [])
        found, _ = self.run_on({"docs/use/p.md": "`missing_fn` `Missing`\n"}, files)
        self.assertEqual(len(found), 2, found)

    def test_a_whole_word_is_required(self):
        files = {"core/src/a.rs": "fn rust_fn_long() {}\n"}
        found, _ = self.run_on({"docs/use/p.md": "`rust_fn`\n"}, files)
        self.assertEqual(len(found), 1, found)

    def test_skipped_spans_are_not_checked(self):
        page = "`cargo test -p x` `--flag` `key: value` `A=b`\n"
        found, out = self.run_on({"docs/use/p.md": page})
        self.assertEqual(found, [])
        self.assertIn("checked 0 references", out)

    def test_local_only_material_is_always_an_error(self):
        files = {"docs/specs/x.md": "x\n"}
        found, _ = self.run_on({"docs/use/p.md": "`docs/specs/x.md` `state_dir`\n"}, files)
        self.assertEqual(len(found), 2, found)

    def test_fenced_content_is_ignored(self):
        page = f"{FENCE}\n`core/nope.rs`\n{FENCE}\n"
        found, _ = self.run_on({"docs/use/p.md": page})
        self.assertEqual(found, [])

    def test_the_count_of_checked_references_is_printed(self):
        files = {"core/src/a.rs": "fn rust_fn() {}\n"}
        _, out = self.run_on({"docs/use/p.md": "`core/src/a.rs` `rust_fn` `plain`\n"}, files)
        self.assertIn("checked 2 references", out)

    def test_spans_with_path_noise_are_not_counted(self):
        files = {"core/src/a.rs": "fn x() {}\n"}
        page = "`core/*.rs` `core/<x>/a.rs` `core/src/a.rs`\n"
        _, out = self.run_on({"docs/use/p.md": page}, files)
        self.assertIn("checked 1 references", out)

    def test_only_exact_dist_dirs_are_skipped(self):
        files = {
            "shell/src/distro/a.ts": "export function distro_fn() {}\n",
            "shell/src/dist/a.ts": "export function dist_fn() {}\n",
        }
        found, _ = self.run_on({"docs/use/p.md": "`distro_fn` `dist_fn`\n"}, files)
        self.assertEqual(len(found), 1, found)
        self.assertIn("dist_fn", found[0])

    def test_tauri_sources_are_indexed(self):
        files = {"shell/src-tauri/src/a.rs": "fn tauri_fn() {}\n"}
        found, _ = self.run_on({"docs/use/p.md": "`tauri_fn`\n"}, files)
        self.assertEqual(found, [])

    def test_a_path_resolves_against_its_own_folder_too(self):
        files = {"shell/src/a.ts": "x\n"}
        found, _ = self.run_on({"shell/README.md": "`src/a.ts`\n"}, files)
        self.assertEqual(found, [])  # not scanned: README is not in a doc dir
        root = self.tree({"shell/README.md": "`src/a.ts`\n"}, files)
        with contextlib.redirect_stdout(io.StringIO()):
            found = dr.problems(root, doc_dirs=(), extra=("shell/README.md",))
        self.assertEqual(found, [])


class ManifestList(unittest.TestCase):
    def test_sources_are_read_from_the_manifest(self):
        sources = dr.manifest_sources(dr.ROOT)
        self.assertIn("README.md", sources)
        self.assertIn("core/AGENTS.md", sources)


class RealRepo(unittest.TestCase):
    def test_this_checkout_passes(self):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = dr.main()
        self.assertEqual(code, 0, out.getvalue())


if __name__ == "__main__":
    unittest.main()
