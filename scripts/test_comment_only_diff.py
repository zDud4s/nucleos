import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import comment_only_diff as cod  # noqa: E402


def bad(path, removed, added):
    hunk = [("-", i + 1, t) for i, t in enumerate(removed)]
    hunk += [("+", i + 1, t) for i, t in enumerate(added)]
    return cod.offending(path, hunk)


class OffendingTest(unittest.TestCase):
    def test_pure_comment_edit_passes(self):
        self.assertEqual(bad("a.rs", ["    // old note"], ["    // new note", ""]), [])

    def test_doc_comment_removal_passes(self):
        self.assertEqual(bad("a.rs", ["/// Does x.", "//! crate", "    * list"], []), [])

    def test_block_comment_lines_pass(self):
        self.assertEqual(bad("a.ts", ["/* old */", " * mid", " */"], ["/** new */"]), [])

    def test_code_change_fails(self):
        self.assertEqual(len(bad("a.rs", ["let x = 1;"], ["let x = 2;"])), 2)

    def test_added_code_line_fails(self):
        self.assertEqual(bad("a.go", [], ["x := 1"]), [("+", 1, "x := 1")])

    def test_trailing_comment_edit_passes(self):
        self.assertEqual(bad("a.rs", ["let x = 1; // old"], ["let x = 1; // new"]), [])
        self.assertEqual(bad("a.rs", ["let x = 1; // old"], ["let x = 1;"]), [])

    def test_url_string_change_fails(self):
        self.assertEqual(len(bad("a.rs", ['let u = "http://x";'], ['let u = "http://y";'])), 2)

    def test_url_string_with_trailing_comment_passes(self):
        self.assertEqual(bad("a.rs", ['let u = "http://x"; // a'], ['let u = "http://x"; // b']), [])

    def test_star_deref_is_code(self):
        self.assertEqual(len(bad("a.rs", ["*x = 1;"], [])), 1)

    def test_rust_attribute_is_code(self):
        self.assertEqual(len(bad("a.rs", ["#[test]"], [])), 1)

    def test_python_hash_comment(self):
        self.assertEqual(bad("a.py", ["# old"], ["# new"]), [])
        self.assertEqual(bad("a.py", ["x = 1  # a"], ["x = 1  # b"]), [])
        self.assertEqual(len(bad("a.py", ['x = "#a"'], ['x = "#b"'])), 2)

    def test_hash_is_code_outside_python(self):
        self.assertEqual(len(bad("a.rs", ["# old"], [])), 1)

    def test_lifetime_and_char_literals(self):
        self.assertEqual(bad("a.rs", ["fn f<'a>(x: &'a str) {} // a"], ["fn f<'a>(x: &'a str) {}"]), [])
        self.assertEqual(len(bad("a.rs", ["let c = '/'; // a", "let d = 1;"], ["let c = '/'; // a", "let d = 2;"])), 2)

    def test_template_literal_needs_identical_line(self):
        self.assertEqual(bad("a.ts", ["const s = `a // b`;"], ["const s = `a // b`;"]), [])
        self.assertEqual(len(bad("a.ts", ["const s = `a // b`;"], ["const s = `a // c`;"])), 2)

    def test_moved_code_line_passes(self):
        self.assertEqual(bad("a.rs", ["let a = 1;", "// c"], ["// c2", "let a = 1;"]), [])


class ParseDiffTest(unittest.TestCase):
    def test_line_numbers(self):
        text = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -5,2 +5 @@\n-// a\n-let x = 1;\n+// b\n"
        [(path, hunk)] = list(cod.parse_diff(text))
        self.assertEqual(path, "a.rs")
        self.assertEqual(hunk, [("-", 5, "// a"), ("-", 6, "let x = 1;"), ("+", 5, "// b")])
        self.assertEqual(cod.offending(path, hunk), [("-", 6, "let x = 1;")])


if __name__ == "__main__":
    unittest.main()
