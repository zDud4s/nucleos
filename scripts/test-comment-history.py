#!/usr/bin/env python3
"""Cover `scripts/comment_history.py`: the ratchet on history-style comments.

Hermetic: every case runs on a throwaway tree.

Run:  python scripts/test-comment-history.py
"""

import contextlib
import importlib.util
import io
import json
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "comment_history.py"
spec = importlib.util.spec_from_file_location("comment_history", SCRIPT)
ch = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ch)


class Counting(unittest.TestCase):
    def count(self, text, name="a.rs"):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / name
            path.write_text(text, encoding="utf-8")
            return ch.count_file(path)

    def test_each_pattern_counts_once_per_line(self):
        self.assertEqual(self.count("// since 2026-01-02\n"), 1)
        self.assertEqual(self.count("/// this is no longer used\n"), 1)
        self.assertEqual(self.count("//! it used to work\n"), 1)
        self.assertEqual(self.count("// added in S12\n"), 1)
        self.assertEqual(self.count("// used to, no longer, 2026-01-02, S3\n"), 1)
        self.assertEqual(self.count("// one S1\n// two S2\n"), 2)

    def test_block_comment_bodies_count(self):
        self.assertEqual(self.count("/*\n * used to be a thing\n */\nfn a() {}\n"), 1)
        self.assertEqual(self.count("/* no longer */ fn a() {}\n"), 1)

    def test_code_lines_count_zero(self):
        self.assertEqual(self.count('let s = "used to";\nlet S1 = 2;\n'), 0)
        self.assertEqual(self.count('let url = "http://x/2026-01-02";\n'), 0)

    def test_used_to_counts_only_as_past_narrative(self):
        self.assertEqual(self.count("// is used to compute the total\n"), 0)
        self.assertEqual(self.count("// it used to return 3\n"), 1)
        self.assertEqual(self.count("// used to be a map\n"), 1)

    def test_sentence_initial_used_to_counts(self):
        self.assertEqual(self.count("// It used to centre the window\n"), 1)
        self.assertEqual(self.count("// This used to be slow\n"), 1)
        self.assertEqual(self.count("// We used to keep a copy\n"), 1)
        self.assertEqual(self.count("// That used to fail\n"), 1)
        self.assertEqual(self.count("// Is used to compute the total\n"), 0)

    def test_spec_steps_need_a_marker_context(self):
        self.assertEqual(self.count("// upload to S3 and hash with S256\n"), 0)
        self.assertEqual(self.count("// S3: the first step\n"), 1)
        self.assertEqual(self.count("// (S12) see below\n"), 1)
        self.assertEqual(self.count("// per spec S4 rules\n"), 1)
        self.assertEqual(self.count("// S256: not a step\n"), 0)

    def test_comments_after_the_prefilter_skip_still_count(self):
        self.assertEqual(self.count("let a = 1;\n/*\nno longer\n*/\nlet b = 2;\n"), 1)
        self.assertEqual(self.count("let a = 1;\nlet b = 2; // no longer\n"), 1)

    def test_failure_message_names_the_exemption(self):
        self.assertIn("history-ok", ch.check({"core/a.rs": 2}, {})[0])

    def test_a_trailing_comment_counts(self):
        self.assertEqual(self.count("let x = 1; // used to be 2\n"), 1)

    def test_word_boundaries(self):
        self.assertEqual(self.count("// S1x and abcS1 and 12026-01-023\n"), 0)

    def test_history_ok_and_quoted_spec_text_are_exempt(self):
        self.assertEqual(self.count("// used to be x // history-ok\n"), 0)
        self.assertEqual(self.count('// the spec says "it is no longer needed"\n'), 0)
        self.assertEqual(self.count('// "no longer" and no longer\n'), 1)

    def test_comment_markers_inside_strings_are_not_comments(self):
        self.assertEqual(self.count('let u = "http://x"; let v = "no longer";\nlet w = "// no longer";\n'), 0)
        self.assertEqual(self.count('const u = "//no longer";\n', "a.ts"), 0)
        self.assertEqual(self.count("const u = 'a // no longer';\n", "a.ts"), 0)
        self.assertEqual(self.count('let s = "/* no longer */";\n'), 0)
        self.assertEqual(self.count('let s = "x\\" // no longer";\n'), 0)

    def test_template_literals_span_lines(self):
        self.assertEqual(self.count("const u = `//${x}\n// no longer\n`;\n", "a.ts"), 0)
        self.assertEqual(self.count("const u = `a\n//${x} 2026-01-02\n`; // no longer\n", "a.ts"), 1)
        self.assertEqual(self.count("let s = `raw\n// no longer\n`\n", "a.go"), 0)

    def test_rust_lifetimes_chars_and_raw_strings(self):
        self.assertEqual(self.count("fn f<'a>(x: &'a str) {} // no longer\n"), 1)
        self.assertEqual(self.count("let c = '/'; // no longer\n"), 1)
        self.assertEqual(self.count("let c = '\''; // no longer\n"), 1)
        self.assertEqual(self.count('let r = r"// no longer";\n'), 0)
        self.assertEqual(self.count('let r = r#"a "// no longer" b"#; // S1\n'), 1)
        self.assertEqual(self.count('let r = r#"\n// no longer\n"#;\n'), 0)
        self.assertEqual(self.count('let r = "a\n// no longer\n";\n'), 0)

    def test_a_comment_after_a_string_still_counts(self):
        self.assertEqual(self.count('let u = "http://x"; // no longer\n'), 1)
        self.assertEqual(self.count("const u = `a`; // no longer\n", "a.ts"), 1)

    def test_ts_and_go_files_are_read_and_others_are_not(self):
        self.assertEqual(self.count("// no longer\n", "a.go"), 1)
        self.assertEqual(self.count("// no longer\n", "a.tsx"), 1)
        self.assertEqual(self.count("// no longer\n", "a.md"), 0)


class Ratchet(unittest.TestCase):
    def tree(self, files):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        for name, text in files.items():
            path = root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text, encoding="utf-8")
        return root

    def test_scan_covers_the_three_roots_and_skips_build_dirs(self):
        root = self.tree(
            {
                "core/src/a.rs": "// no longer\n",
                "sidecars/x/a.go": "// no longer\n// no longer\n",
                "shell/src/a.ts": "// S1\n",
                "shell/src/clean.ts": "// fine\n",
                "shell/node_modules/p/a.ts": "// no longer\n",
                "core/target/a.rs": "// no longer\n",
                "shell/dist/a.ts": "// no longer\n",
                "shell/dist-remote/a.ts": "// no longer\n",
                "shell/src-tauri/src/a.rs": "// no longer\n",
                "shell/src/distro/a.ts": "// no longer\n",
                "scripts/a.rs": "// no longer\n",
            }
        )
        self.assertEqual(
            ch.scan(root),
            {
                "core/src/a.rs": 1,
                "sidecars/x/a.go": 2,
                "shell/src/a.ts": 1,
                "shell/src-tauri/src/a.rs": 1,
                "shell/src/distro/a.ts": 1,
            },
        )

    def test_growth_and_new_files_fail_and_lowering_passes(self):
        base = {"core/src/a.rs": 2}
        self.assertEqual(ch.check({"core/src/a.rs": 2}, base), [])
        self.assertEqual(ch.check({"core/src/a.rs": 1}, base), [])
        self.assertEqual(len(ch.check({"core/src/a.rs": 3}, base)), 1)
        self.assertEqual(len(ch.check({"core/src/a.rs": 2, "core/src/b.rs": 1}, base)), 1)

    def run_main(self, root, *args):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = ch.main(root, list(args))
        return code, out.getvalue()

    def test_update_shrinks_the_baseline_and_never_adds_a_clean_file(self):
        root = self.tree({"core/src/a.rs": "// no longer\n", "core/src/clean.rs": "// ok\n"})
        base = root / "scripts" / "comment-history-baseline.json"
        base.parent.mkdir()
        base.write_text(json.dumps({"core/src/a.rs": 3, "core/src/gone.rs": 1}), encoding="utf-8")
        self.assertEqual(self.run_main(root)[0], 0)  # a is lower than its entry
        code, _ = self.run_main(root, "--update")
        self.assertEqual(code, 0)
        self.assertEqual(json.loads(base.read_text(encoding="utf-8")), {"core/src/a.rs": 1})

    def test_main_fails_on_growth(self):
        root = self.tree({"core/src/a.rs": "// no longer\n// no longer\n"})
        base = root / "scripts" / "comment-history-baseline.json"
        base.parent.mkdir()
        base.write_text(json.dumps({"core/src/a.rs": 1}), encoding="utf-8")
        code, out = self.run_main(root)
        self.assertEqual(code, 1)
        self.assertIn("core/src/a.rs", out)


class RealRepo(unittest.TestCase):
    def test_this_checkout_passes(self):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = ch.main()
        self.assertEqual((code, out.getvalue()), (0, ""))


if __name__ == "__main__":
    unittest.main()
