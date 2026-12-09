#!/usr/bin/env python3
"""Final-gate reuse of the result cache (`scripts/heavy_cache.py`): an unfiltered `cargo clippy`
or `cargo nextest run`/`cargo test` under NUCLEOS_HEAVY_FULL=1 or in a postgate-/integration- tree
replays an exact-key green (`hit_full`) and stores its own; a stale failed-first record from
another source state no longer blocks a hit. Reuses the harness of test_heavy_cache.
"""

from __future__ import annotations

import os
import sys
import time
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
sys.path.insert(0, str(HERE.parent))
import heavy_cache as hc  # noqa: E402
import test_heavy_cache as base  # noqa: E402
import test_heavy_fingerprint as _fp  # noqa: E402

CLIPPY = ["cargo", "clippy", "-p", "x", "--all-targets", "--", "-D", "warnings"]
NEXTEST = ["cargo", "nextest", "run", "-p", "x", "--max-fail=1"]


class ReplayRuleTests(unittest.TestCase):
    KNOWN = {"exe": "1:2", "rustc": "3:4", "rustup_toolchain": ""}

    def test_full_runs_that_may_replay(self) -> None:
        for argv in (CLIPPY, NEXTEST, ["cargo", "test"], ["cargo", "clippy"],
                     ["cargo", "test", "-p", "x", "--target-dir", "td", "-j", "4",
                      "--", "--test-threads", "2"],
                     ["cargo", "nextest", "run", "--test-threads", "8", "--no-fail-fast"],
                     ["cargo.exe", "test", "--manifest-path", "a/Cargo.toml"]):
            with self.subTest(argv=argv):
                self.assertTrue(hc.final_replayable(argv, self.KNOWN))

    def test_targeted_or_other_runs_never_replay(self) -> None:
        for argv in (["cargo", "nextest", "run", "-p", "x", "-E", "test(/^a::/)"],
                     ["cargo", "nextest", "run", "--filter-expr=test(a)"],
                     ["cargo", "nextest", "run", "a::one"],
                     ["cargo", "nextest", "run", "--partition", "count:1/2"],
                     ["cargo", "test", "-p", "x", "test_wiring::"],
                     ["cargo", "test", "--", "a::one"],
                     ["cargo", "test", "--", "--skip", "slow"],
                     ["cargo", "test", "--", "--exact", "a::one"],
                     ["cargo", "check"], ["cargo", "build"], ["go", "test", "./..."],
                     ["npm", "test"], ["bash", "scripts/gates.sh"], []):
            with self.subTest(argv=argv):
                self.assertFalse(hc.final_replayable(argv, self.KNOWN))

    def test_unknown_toolchain_part_never_replays(self) -> None:
        self.assertFalse(hc.final_replayable(CLIPPY, dict(self.KNOWN, rustc=hc.UNKNOWN)))
        self.assertFalse(hc.final_replayable(CLIPPY, {"all": hc.UNKNOWN}))


class ReuseTests(unittest.TestCase):
    setUp_base = base.CacheTests.setUp
    run_cmd_base = base.CacheTests.run_cmd
    calls = base.CacheTests.calls
    rows = base.CacheTests.rows
    entries = base.CacheTests.entries
    ARGV = NEXTEST

    def setUp(self) -> None:
        self.setUp_base()
        # A known toolchain: a rustc on PATH and an empty RUSTUP_HOME (no settings file).
        rustc = self.bin / ("rustc.cmd" if os.name == "nt" else "rustc")
        rustc.write_text("@echo off\r\n" if os.name == "nt" else "#!/bin/sh\n", encoding="utf-8")
        if os.name != "nt":
            rustc.chmod(0o755)
        self.rustc = rustc
        (self.tmp / "rustup").mkdir()

    def run_cmd(self, argv, out=base.OK_OUT, exit_code=0, cwd=None, **env_kw):
        env = {"PATH": str(self.bin) + os.pathsep + os.environ.get("PATH", ""),
               "RUSTUP_HOME": str(self.tmp / "rustup"), "RUSTUP_TOOLCHAIN": "stable"}
        env.update(env_kw)
        return self.run_cmd_base(argv, out, exit_code, cwd, **env)

    def outcome(self) -> str:
        return [r for r in self.rows() if "cache" in r][-1]["cache"]

    # -- hits

    def test_full_run_hits_an_exact_green(self) -> None:
        for argv in (NEXTEST, CLIPPY, ["cargo", "test", "-p", "x"]):
            with self.subTest(argv=argv):
                self.assertEqual(self.run_cmd(argv, NUCLEOS_HEAVY_FULL="1")[3], 1)
                self.assertEqual(self.outcome(), "miss_full")
                rc, out, err, ran = self.run_cmd(argv, "should not be shown\n", 7,
                                                  NUCLEOS_HEAVY_FULL="1")
                self.assertEqual((rc, ran), (0, 0), "an exact green replays in the final gate")
                self.assertEqual(self.outcome(), "hit_full")
                self.assertIn("CACHED", err)
                self.assertNotIn("should not be shown", out)

    def test_agent_green_replays_in_the_final_gate(self) -> None:
        self.assertEqual(self.run_cmd(self.ARGV)[3], 1)
        self.assertEqual(self.run_cmd(self.ARGV, NUCLEOS_HEAVY_FULL="1")[3], 0)
        self.assertEqual(self.outcome(), "hit_full")

    def test_final_gate_tree_cwd_hits(self) -> None:
        for name in ("postgate-demo", "integration-7"):
            with self.subTest(tree=name):
                tree = _fp.make_repo(self.tmp / "gt" / ".nucleos" / "worktrees" / name)
                # every throwaway repo has the same content: make this tree its own source state
                (tree / "own.txt").write_text(name, encoding="utf-8")
                self.assertEqual(self.run_cmd(self.ARGV, cwd=tree)[3], 1)
                self.assertEqual(self.outcome(), "miss_full")
                self.assertEqual(self.run_cmd(self.ARGV, cwd=tree)[3], 0)
                self.assertEqual(self.outcome(), "hit_full")

    def test_force_and_cache_off_still_run(self) -> None:
        self.run_cmd(self.ARGV, NUCLEOS_HEAVY_FULL="1")
        self.assertEqual(self.run_cmd(self.ARGV, NUCLEOS_HEAVY_FULL="1",
                                      NUCLEOS_HEAVY_FORCE="1")[3], 1)
        self.assertEqual(self.outcome(), "skip_forced")
        self.assertEqual(self.run_cmd(self.ARGV, NUCLEOS_HEAVY_FULL="1",
                                      NUCLEOS_HEAVY_CACHE="0")[3], 1)

    # -- misses

    def test_tree_change_misses(self) -> None:
        self.run_cmd(self.ARGV, NUCLEOS_HEAVY_FULL="1")
        (self.repo / "new.rs").write_text("fn z() {}\n", encoding="utf-8")
        self.assertEqual(self.run_cmd(self.ARGV, NUCLEOS_HEAVY_FULL="1")[3], 1)
        self.assertEqual(self.outcome(), "miss_full")

    def test_toolchain_change_misses(self) -> None:
        self.run_cmd(self.ARGV, NUCLEOS_HEAVY_FULL="1")
        self.assertEqual(self.run_cmd(self.ARGV, NUCLEOS_HEAVY_FULL="1",
                                      RUSTUP_TOOLCHAIN="nightly")[3], 1)
        self.rustc.write_text(self.rustc.read_text(encoding="utf-8") + "\nrem upgraded\n",
                              encoding="utf-8")
        os.utime(self.rustc, ns=(time.time_ns() + 10**9, time.time_ns() + 10**9))
        self.assertEqual(self.run_cmd(self.ARGV, NUCLEOS_HEAVY_FULL="1")[3], 1,
                         "a new rustc must really run")

    def test_toolchain_file_change_misses(self) -> None:
        self.run_cmd(self.ARGV, NUCLEOS_HEAVY_FULL="1")
        (self.repo / "rust-toolchain.toml").write_text('[toolchain]\nchannel = "1.99.0"\n',
                                                       encoding="utf-8")
        self.assertEqual(self.run_cmd(self.ARGV, NUCLEOS_HEAVY_FULL="1")[3], 1)

    def test_relevant_env_change_misses(self) -> None:
        self.run_cmd(self.ARGV, NUCLEOS_HEAVY_FULL="1")
        self.assertEqual(self.run_cmd(self.ARGV, NUCLEOS_HEAVY_FULL="1",
                                      RUSTFLAGS="-Dwarnings")[3], 1)

    def test_unknown_toolchain_never_replays_or_stores(self) -> None:
        missing = str(self.tmp / "no-such-rustc")
        self.run_cmd(self.ARGV, NUCLEOS_HEAVY_FULL="1", RUSTC=missing)
        self.assertEqual(self.outcome(), "skip_full")
        self.assertEqual(self.entries(), [])
        self.assertEqual(self.run_cmd(self.ARGV, NUCLEOS_HEAVY_FULL="1", RUSTC=missing)[3], 1)

    def test_targeted_full_run_never_replays(self) -> None:
        argv = ["cargo", "nextest", "run", "-p", "x", "-E", "test(/^a::/)"]
        self.run_cmd(argv)  # an agent green of the very same argv and tree
        self.assertEqual(self.run_cmd(argv, NUCLEOS_HEAVY_FULL="1")[3], 1)
        self.assertEqual(self.outcome(), "skip_full")

    # -- red

    def test_red_is_never_stored_and_drops_an_older_green(self) -> None:
        self.run_cmd(self.ARGV, NUCLEOS_HEAVY_FULL="1")
        self.assertEqual(len(self.entries()), 1)
        rc, _, _, ran = self.run_cmd(self.ARGV, base.CARGO_FAIL, 101, NUCLEOS_HEAVY_FULL="1",
                                     NUCLEOS_HEAVY_FORCE="1")
        self.assertEqual((rc, ran), (101, 1))
        self.assertEqual(self.entries(), [], "a red run drops the green of its key")
        rc, _, _, ran = self.run_cmd(self.ARGV, base.CARGO_FAIL, 101, NUCLEOS_HEAVY_FULL="1")
        self.assertEqual((rc, ran), (101, 1), "and a red is never replayed")
        self.assertEqual(self.entries(), [])

    # -- failed-first

    def test_stale_failfirst_record_from_another_tree_does_not_block_a_hit(self) -> None:
        argv = ["cargo", "test", "-p", "x"]
        self.assertEqual(self.run_cmd(argv)[3], 1)  # green on tree A
        tracked = next(p for p in self.repo.rglob("*.rs") if ".git" not in p.parts)
        original = tracked.read_text(encoding="utf-8")
        tracked.write_text(original + "\n// broken\n", encoding="utf-8")
        self.assertEqual(self.run_cmd(argv, base.CARGO_FAIL, 101)[0], 101)  # red on tree B
        tracked.write_text(original, encoding="utf-8")  # back to tree A
        rc, _, _, ran = self.run_cmd(argv, base.CARGO_FAIL, 101)
        self.assertEqual((rc, ran), (0, 0), "tree A's green still holds")
        self.assertEqual(self.outcome(), "hit")

    def test_failfirst_record_of_the_same_state_still_blocks(self) -> None:
        argv = ["cargo", "test", "-p", "y"]
        self.run_cmd(argv, base.CARGO_FAIL, 101)
        self.run_cmd(argv)
        self.assertEqual(self.outcome(), "skip_failfirst")


if __name__ == "__main__":
    unittest.main()
