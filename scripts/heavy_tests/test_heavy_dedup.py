#!/usr/bin/env python3
"""Unit tests for scripts/heavy_dedup.py (dedup of identical queued requests, spec 3.7)."""

from __future__ import annotations

import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import heavy_dedup as dd  # noqa: E402

WT = "C:/w/a"
ARGV = ["cargo", "clippy", "-p", "core", "--tests"]


def qentry(arrival, pid, argv=ARGV, wt=WT, th="t1", prio="5", **extra):
    rec = dd.stamp({"pid": pid, "ctime": 1.0, "prio": 5, "worktree": wt, "argv": argv},
                   wt, argv, th)
    rec.update(extra)
    return (Path(f"/q/{prio}-{arrival}-{pid}"), rec)


class IdentityTests(unittest.TestCase):
    def test_program_spelling_normalized(self):
        a = dd.identity_key(WT, ["C:\\bin\\Cargo.EXE"] + ARGV[1:], "t")
        self.assertEqual(a, dd.identity_key(WT, ARGV, "t"))

    def test_worktree_spelling_normalized(self):
        self.assertEqual(dd.identity_key("C:\\w\\a\\", ARGV, "t"),
                         dd.identity_key("C:/w/a", ARGV, "t"))

    def test_differs_by_argv_worktree_hash(self):
        base = dd.identity_key(WT, ARGV, "t")
        self.assertNotEqual(base, dd.identity_key(WT, ARGV + ["x"], "t"))
        self.assertNotEqual(base, dd.identity_key("C:/w/b", ARGV, "t"))
        self.assertNotEqual(base, dd.identity_key(WT, ARGV, "u"))

    def test_unknown_hash_has_no_key(self):
        self.assertIsNone(dd.identity_key(WT, ARGV, None))
        self.assertIsNone(dd.identity_key(WT, ARGV, ""))

    def test_stamp_is_additive_copy(self):
        rec = {"pid": 1, "argv": ARGV}
        out = dd.stamp(rec, WT, ARGV, "t")
        self.assertNotIn("dedup_key", rec)
        self.assertEqual(out["pid"], 1)
        self.assertEqual(out["dedup_key"], dd.identity_key(WT, ARGV, "t"))
        self.assertEqual(out["dedup_shape"], dd.shape_key(WT, ARGV))
        self.assertEqual(out["tree_hash"], "t")


class MatchTests(unittest.TestCase):
    def test_identical_returns_oldest_queued(self):
        q = [qentry(300, 3), qentry(100, 1), qentry(200, 2)]
        got = dd.find_identical(q, dd.identity_key(WT, ARGV, "t1"))
        self.assertEqual(dd.entry_id(got), "100-1")

    def test_identical_skips_running_and_superseded(self):
        q = [qentry(100, 1, admitted=True), qentry(150, 4, started=1.0),
             qentry(200, 2, superseded=True), qentry(300, 3)]
        self.assertEqual(dd.entry_id(dd.find_identical(q, dd.identity_key(WT, ARGV, "t1"))),
                         "300-3")

    def test_identical_none_when_only_running(self):
        q = [qentry(100, 1, running=True)]
        self.assertIsNone(dd.find_identical(q, dd.identity_key(WT, ARGV, "t1")))
        self.assertIsNone(dd.find_identical(q, None))

    def test_identical_ignores_unstamped_records(self):
        q = [(Path("/q/5-100-1"), {"pid": 1, "argv": ARGV, "worktree": WT})]
        self.assertIsNone(dd.find_identical(q, dd.identity_key(WT, ARGV, "t1")))

    def test_bare_records_accepted(self):
        _, rec = qentry(100, 1)
        rec["arrival_ns"] = 100
        got = dd.find_identical([rec], rec["dedup_key"])
        self.assertIs(got, rec)
        self.assertEqual(dd.entry_id(got), "100-1")

    def test_superseded_oldest_with_other_hash(self):
        q = [qentry(300, 3, th="old2"), qentry(100, 1, th="old1"), qentry(50, 9, th="new"),
             qentry(10, 8, th="old0", argv=ARGV + ["x"]), qentry(20, 7, th="old0", wt="C:/w/b")]
        got = dd.find_superseded(q, WT, ARGV, "new")
        self.assertEqual(dd.entry_id(got), "100-1")

    def test_superseded_never_running_nor_unknown_hash(self):
        q = [qentry(100, 1, th="old", admitted=True), qentry(200, 2, th=None)]
        self.assertIsNone(dd.find_superseded(q, WT, ARGV, "new"))
        self.assertIsNone(dd.find_superseded([qentry(100, 1, th="old")], WT, ARGV, None))

    def test_entry_id_ignores_priority_and_vip(self):
        self.assertEqual(dd.entry_id((Path("/q/v-123-9"), {})), "123-9")
        self.assertEqual(dd.entry_id((Path("/q/2-123-9"), {})), "123-9")


class ResultTests(unittest.TestCase):
    def setUp(self):
        self.dir = Path(tempfile.mkdtemp(prefix="dedup-test-"))

    def tearDown(self):
        shutil.rmtree(self.dir, ignore_errors=True)

    def test_pending_then_done(self):
        self.assertIsNone(dd.read_result(self.dir, "1-1"))
        dd.publish_result(self.dir, "1-1", 3, now=10.0)
        got = dd.read_result(self.dir, "1-1")
        self.assertEqual((got["outcome"], got["exit"]), (dd.OUTCOME_DONE, 3))

    def test_superseded_explicit_until_replacement_done(self):
        dd.mark_superseded(self.dir, "1-1", "2-2")
        got = dd.read_result(self.dir, "1-1")
        self.assertEqual(got["outcome"], dd.OUTCOME_SUPERSEDED)
        self.assertEqual(got["exit"], dd.EXIT_SUPERSEDED)
        dd.publish_result(self.dir, "2-2", 0)
        got = dd.read_result(self.dir, "1-1")
        self.assertEqual((got["outcome"], got["exit"], got["via"]), (dd.OUTCOME_DONE, 0, ["1-1"]))
        self.assertEqual(dd.read_result(self.dir, "1-1", follow=False)["outcome"],
                         dd.OUTCOME_SUPERSEDED)

    def test_superseded_chain_and_cycle(self):
        dd.mark_superseded(self.dir, "1-1", "2-2")
        dd.mark_superseded(self.dir, "2-2", "3-3")
        dd.publish_result(self.dir, "3-3", 1)
        got = dd.read_result(self.dir, "1-1")
        self.assertEqual((got["exit"], got["via"]), (1, ["1-1", "2-2"]))
        dd.mark_superseded(self.dir, "4-4", "5-5")
        dd.mark_superseded(self.dir, "5-5", "4-4")
        self.assertEqual(dd.read_result(self.dir, "4-4")["outcome"], dd.OUTCOME_SUPERSEDED)

    def test_attach_lists_waiters(self):
        dd.attach(self.dir, "1-1", 11, ctime=2.0)
        dd.attach(self.dir, "1-1", 12)
        self.assertEqual(sorted(a["pid"] for a in dd.attached(self.dir, "1-1")), [11, 12])
        self.assertEqual(dd.attached(self.dir, "9-9"), [])

    def test_prune_old_results(self):
        dd.publish_result(self.dir, "1-1", 0, now=0.0)
        dd.attach(self.dir, "1-1", 11)
        dd.publish_result(self.dir, "2-2", 0, now=1000.0)
        self.assertEqual(dd.prune(self.dir, ttl_s=500.0, now=1000.0), 1)
        self.assertIsNone(dd.read_result(self.dir, "1-1"))
        self.assertFalse((dd.dedup_dir(self.dir) / "1-1.att").exists())
        self.assertIsNotNone(dd.read_result(self.dir, "2-2"))

    def test_result_file_is_json(self):
        dd.publish_result(self.dir, "1-1", 0, now=1.0, note="x")
        rec = json.loads((dd.dedup_dir(self.dir) / "1-1.json").read_text(encoding="utf-8"))
        self.assertEqual(rec["note"], "x")


def _git(cwd, *args):
    subprocess.run(["git", *args], cwd=cwd, check=True, capture_output=True)


@unittest.skipIf(shutil.which("git") is None, "git not available")
class TreeHashTests(unittest.TestCase):
    def setUp(self):
        self.dir = Path(tempfile.mkdtemp(prefix="dedup-git-"))
        _git(self.dir, "init", "-q")
        _git(self.dir, "config", "user.email", "t@example.invalid")
        _git(self.dir, "config", "user.name", "t")
        (self.dir / "a.txt").write_text("one", encoding="utf-8")
        _git(self.dir, "add", "a.txt")
        _git(self.dir, "commit", "-q", "-m", "init")

    def tearDown(self):
        shutil.rmtree(self.dir, ignore_errors=True)

    def _both(self):
        return dd.tree_hash(self.dir), dd._fallback_tree_hash(str(self.dir))

    def test_stable_then_changes_with_dirty_and_untracked(self):
        clean = self._both()
        self.assertTrue(all(clean))
        self.assertEqual(clean, self._both())
        (self.dir / "a.txt").write_text("two", encoding="utf-8")
        dirty = self._both()
        self.assertNotEqual(clean[0], dirty[0])
        self.assertNotEqual(clean[1], dirty[1])
        (self.dir / "b.txt").write_text("new", encoding="utf-8")
        untracked = self._both()
        self.assertNotEqual(dirty[0], untracked[0])
        self.assertNotEqual(dirty[1], untracked[1])

    def test_not_a_repo(self):
        other = Path(tempfile.mkdtemp(prefix="dedup-nogit-"))
        try:
            if not _outside_repo(other):
                self.skipTest("temp dir lies inside a git repository")
            self.assertIsNone(dd.tree_hash(other, source_state=lambda _c: None))
        finally:
            shutil.rmtree(other, ignore_errors=True)

    def test_source_state_override_used(self):
        self.assertEqual(dd.tree_hash(self.dir, source_state=lambda _c: ("abc", "h")), "abc")


def _outside_repo(path: Path) -> bool:
    r = subprocess.run(["git", "rev-parse", "--show-toplevel"], cwd=path, capture_output=True)
    return r.returncode != 0


if __name__ == "__main__":
    unittest.main()
