#!/usr/bin/env python3
"""Cover the plain-`.begin()` guard of `scripts/check_invariants.py` (G2, db-scale).

Run:  python scripts/test_begin_invariants.py
"""

import importlib.util
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "check_invariants.py"
spec = importlib.util.spec_from_file_location("check_invariants", SCRIPT)
ci = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ci)


class PlainBegin(unittest.TestCase):
    def test_allowlist_parses_counts_and_skips_comments(self):
        text = "# note\n\n2 core/src/a.rs\nbad line\n1 core/src/b/c.rs\n"
        self.assertEqual(
            ci.begin_allowlist(text), {"core/src/a.rs": 2, "core/src/b/c.rs": 1}
        )

    def test_a_new_file_or_a_higher_count_is_refused(self):
        allowed = {"core/src/a.rs": 1}
        self.assertEqual(ci.begin_problems_for({"core/src/a.rs": 1}, allowed), [])
        self.assertEqual(ci.begin_problems_for({"core/src/a.rs": 0}, allowed), [])
        self.assertEqual(len(ci.begin_problems_for({"core/src/a.rs": 2}, allowed)), 1)
        self.assertEqual(
            len(ci.begin_problems_for({"core/src/new.rs": 1}, allowed)), 1
        )

    def test_counting_sees_pool_begin_but_not_begin_with_or_begin_write(self):
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "core" / "src"
            src.mkdir(parents=True)
            (src / "x.rs").write_text(
                "fn a() { let t = pool.begin().await; }\n"
                'fn b() { pool.begin_with("BEGIN IMMEDIATE"); }\n'
                "fn c() { storage::begin_write(&pool); }\n",
                encoding="utf-8",
            )
            self.assertEqual(ci.begin_counts(Path(tmp)), {"core/src/x.rs": 1})

    def test_the_real_tree_is_within_its_allowlist(self):
        self.assertEqual(ci.begin_problems(ci.ROOT), [])

    def test_the_read_first_sites_no_longer_use_a_plain_begin(self):
        counts = ci.begin_counts(ci.ROOT)
        for gone in (
            "core/src/channels/outbox/ack.rs",
            "core/src/channels/streaming.rs",
        ):
            self.assertNotIn(gone, counts)
        self.assertEqual(counts["core/src/verify/postgate.rs"], 1)


class RetriedWrites(unittest.TestCase):
    def test_a_site_without_the_retry_is_refused_and_a_comment_does_not_count(self):
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "core" / "src"
            src.mkdir(parents=True)
            (src / "x.rs").write_text(
                "// storage::retry_write(\nfn a() { crate::storage::retry_write(|| q()); }\n",
                encoding="utf-8",
            )
            check = ci.retried_write_problems
            self.assertEqual(check(Path(tmp), {"core/src/x.rs": 1}), [])
            self.assertEqual(len(check(Path(tmp), {"core/src/x.rs": 2})), 1)
            self.assertEqual(len(check(Path(tmp), {"core/src/gone.rs": 1})), 1)

    def test_the_real_tree_keeps_its_retried_writes(self):
        self.assertEqual(ci.retried_write_problems(ci.ROOT), [])


class BareBash(unittest.TestCase):
    def test_a_production_bare_bash_spawn_is_refused_but_tests_and_comments_are_not(self):
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "core" / "src"
            src.mkdir(parents=True)
            (src / "bad.rs").write_text(
                'fn a() { let c = tokio::process::Command::new("bash"); }\n'
                'fn b() { std::process::Command::new( "bash" ); }\n',
                encoding="utf-8",
            )
            (src / "ok.rs").write_text(
                '// Command::new("bash")\n'
                "fn a() { Command::new(git_bash::program()); }\n"
                "#[cfg(test)]\nmod tests {\n"
                '    fn t() { Command::new("bash"); }\n}\n',
                encoding="utf-8",
            )
            (src / "tests.rs").write_text('fn t() { Command::new("bash"); }\n', encoding="utf-8")
            problems = ci.bare_bash_problems(Path(tmp))
            self.assertEqual(len(problems), 1)
            self.assertIn("core/src/bad.rs: 2 ", problems[0])
            self.assertIn("git_bash::resolve()", problems[0])

    def test_the_real_tree_has_no_bare_bash_spawn(self):
        self.assertEqual(ci.bare_bash_problems(ci.ROOT), [])


if __name__ == "__main__":
    unittest.main()
