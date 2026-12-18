#!/usr/bin/env python3
"""Tests for the broker-throughput change in `scripts/heavy.py` / `scripts/heavy_watch.py`: the
queue wait is unbounded by default, the queue is served round-robin across trees, a full suite's
child gets a CPU share through the environment, the target-slot count is derived, and `status`
prints the derived values with their source.

    python -m pytest -q scripts/heavy_tests/test_heavy_throughput_broker.py

Hermetic: the state lives in a temp NUCLEOS_HEAVY_DIR, nothing is compiled. Only `Status` starts a
process (`heavy.py status`, which takes no token).
"""

from __future__ import annotations

import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
HEAVY_PY = ROOT / "scripts" / "heavy.py"
WATCH = ROOT / "scripts" / "heavy_watch.py"
INF = float("inf")
SUITE = "cargo|nextest|nucleos-base+nucleos-core|a|c"
S = 1_000_000_000


def load_watch():
    # `heavy_watch` puts scripts/ on sys.path and imports `heavy` itself.
    scratch = tempfile.mkdtemp(prefix="heavy-tp-load-")
    try:
        with mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_DIR": scratch}):
            spec = importlib.util.spec_from_file_location("heavy_watch_throughput", WATCH)
            mod = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(mod)
            return mod
    finally:
        shutil.rmtree(scratch, True)


W = load_watch()
heavy = W.heavy


class Base(unittest.TestCase):
    def setUp(self):
        p = mock.patch.dict(os.environ)
        p.start()
        self.addCleanup(p.stop)
        for k in list(os.environ):
            if k.startswith("NUCLEOS_HEAVY") or k in ("NUCLEOS_TREE_ID", "NEXTEST_TEST_THREADS",
                                                       "RUST_TEST_THREADS", "BASH_DEFAULT_TIMEOUT_MS",
                                                       "BASH_MAX_TIMEOUT_MS"):
                os.environ.pop(k, None)
        self.tmp = Path(tempfile.mkdtemp(prefix="heavy-tp-"))
        self.addCleanup(shutil.rmtree, self.tmp, True)
        os.environ["NUCLEOS_HEAVY_DIR"] = str(self.tmp)


class WaitMax(Base):
    def test_default_unbounded(self):
        self.assertEqual(heavy.wait_max_s(None, "agent-1"), INF)
        self.assertEqual(heavy.wait_max_s(None, None), INF)
        # Garbage and non-positive values are no cap either.
        for bad in ("abc", "0", "-5", ""):
            os.environ["NUCLEOS_HEAVY_WAIT_MAX"] = bad
            self.assertEqual(heavy.wait_max_s(bad, None), INF, bad)
            self.assertEqual(heavy.wait_max_s(None, "a"), INF, bad)
        # The old constants stay importable.
        self.assertEqual(heavy.AGENT_WAIT_MAX_S, 540.0)
        self.assertEqual(heavy.CALLER_WAIT_MAX_S, 3600.0)

    def test_the_child_bash_timeout_bounds_the_wait_so_exit_75_comes_first(self):
        """D6: with the daemon's BASH_DEFAULT_TIMEOUT_MS (600000) the wait ends at 570 s, before
        the Bash tool would kill the call; an explicit cap still wins; garbage means no cap."""
        os.environ["BASH_DEFAULT_TIMEOUT_MS"] = "600000"
        self.assertEqual(heavy.wait_max_s(None, "leaf-x"), 570.0)
        self.assertEqual(heavy.wait_max_s("30", "leaf-x"), 30.0)
        os.environ["NUCLEOS_HEAVY_WAIT_MAX"] = "45"
        self.assertEqual(heavy.wait_max_s(None, None), 45.0)
        del os.environ["NUCLEOS_HEAVY_WAIT_MAX"]
        # The stall watchdog (76) fires at 600 s, inside BASH_MAX_TIMEOUT_MS (720000).
        self.assertLess(heavy.stall_secs(), 720.0)
        for bad in ("abc", "0", "-5", "", "inf", "nan"):
            os.environ["BASH_DEFAULT_TIMEOUT_MS"] = bad
            self.assertEqual(heavy.wait_max_s(None, None), INF, bad)

    def test_flag_and_env_still_cap(self):
        self.assertEqual(heavy.wait_max_s("30", True), 30.0)
        self.assertEqual(heavy.wait_max_s("30", False), 30.0)
        os.environ["NUCLEOS_HEAVY_WAIT_MAX"] = "45"
        self.assertEqual(heavy.wait_max_s(None, True), 45.0)
        self.assertEqual(heavy.wait_max_s(None, False), 45.0)
        self.assertEqual(heavy.wait_max_s("30", True), 30.0)  # the flag wins over the env

    def test_watch_waiter_cap_unbounded_has_no_countdown(self):
        self.assertEqual(W.waiter_cap({"agent": "main"}), INF)
        self.assertEqual(W.waiter_cap({}), INF)
        for age in (0, 540, 3600, 10 ** 6):
            self.assertIsNone(W.exit75_in(age, W.waiter_cap({"agent": "main"})), age)
        os.environ["NUCLEOS_HEAVY_WAIT_MAX"] = "100"
        self.assertEqual(W.waiter_cap({}), 100.0)
        self.assertEqual(W.exit75_in(70, W.waiter_cap({})), 30)

    def test_acquire_token_with_inf_cap_waits_until_pid_death(self):
        """A waiter with no cap stays queued while the holder lives and is admitted once the
        holder's pid is gone (the dead holder's record is reaped). Guards the inf plumbing."""
        os.environ["NUCLEOS_HEAVY_CAPACITY"] = "1"  # static admission: one weight-1 job at a time
        os.environ["NUCLEOS_HEAVY_POLL_S"] = "0.05"
        os.environ["NUCLEOS_HEAVY_ALIVE_TTL_S"] = "0.1"
        holder = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(120)"])
        self.addCleanup(holder.wait)
        self.addCleanup(holder.kill)
        _, hct = heavy.proc_identity(holder.pid)
        held = self.tmp / "held"
        held.mkdir(parents=True)
        (held / str(holder.pid)).write_text(json.dumps({
            "pid": holder.pid, "ctime": hct, "weight": 1, "prio": 1, "agent": None,
            "worktree": str(self.tmp), "argv": ["cargo", "test"]}), encoding="utf-8")
        _, ct = heavy.proc_identity(os.getpid())
        rec = {"pid": os.getpid(), "ctime": ct, "weight": 1, "prio": 1, "agent": None,
               "worktree": str(self.tmp), "argv": ["cargo", "test"]}
        out: list = []
        t = threading.Thread(target=lambda: out.append(heavy.acquire_token(self.tmp, rec, INF)),
                             daemon=True)
        t.start()
        t.join(2.0)
        self.assertTrue(t.is_alive(), f"the waiter left the queue while the holder lived: {out}")
        holder.kill()
        holder.wait()
        t.join(20.0)
        self.assertFalse(t.is_alive(), "the waiter was not admitted after the holder died")
        self.assertTrue(out and out[0][0], out)


def entry(base_ns: int, prio: int, off_s: float, pid: int, **rec_extra):
    """A queue entry: `<prio>-<arrival_ns>-<pid>` and its record."""
    arrival = base_ns + int(off_s * S)
    return (Path(f"{prio}-{arrival}-{pid}"), {"prio": prio, "pid": pid, **rec_extra})


class Fairness(Base):
    def setUp(self):
        super().setUp()
        os.environ["NUCLEOS_HEAVY_QUEUE_AGE_S"] = "0"  # no aging: only priority and rank count
        self.base = time.time_ns() - 60 * S  # younger than TREE_STARVE_S

    def order(self, *items) -> list[int]:
        out = heavy._queue_order(list(items), self.tmp)
        return [int(f.name.rsplit("-", 1)[1]) for f, _ in out]

    def test_oldest_tree_first_same_priority(self):
        e = lambda off, pid, tree: entry(self.base, 1, off, pid, tree=tree)  # noqa: E731
        items = [e(0, 1, "A"), e(1, 2, "A"), e(2, 3, "A"),   # tree A queued three
                 e(3, 4, "B"), e(4, 5, "B"),                 # tree B two, later
                 e(5, 6, "C")]                               # tree C one, last
        # The oldest tree (first seen earliest) is served whole, then the next one.
        self.assertEqual(self.order(*items), [1, 2, 3, 4, 5, 6])
        self.assertEqual(self.order(*reversed(items)), [1, 2, 3, 4, 5, 6])  # input order is moot

    def test_arrival_order_kept_inside_one_tree(self):
        e = lambda off, pid, tree: entry(self.base, 1, off, pid, tree=tree)  # noqa: E731
        self.assertEqual(self.order(e(2, 3, "A"), e(0, 1, "A"), e(1, 2, "A")), [1, 2, 3])
        # A younger tree never overtakes an older one's entries.
        items = [e(0, 1, "A"), e(1, 2, "A"), e(5, 3, "B")]
        self.assertEqual(self.order(*items), [1, 2, 3])
        # No tree information at all (no tree id, no worktree): plain arrival order.
        bare = [entry(self.base, 1, off, pid) for off, pid in ((2, 3), (0, 1), (1, 2))]
        self.assertEqual(self.order(*bare), [1, 2, 3])

    def test_priority_beats_round_robin(self):
        items = [entry(self.base, 1, 0, 1, tree="A"), entry(self.base, 1, 1, 2, tree="A"),
                 entry(self.base, 1, 2, 3, tree="B"),
                 entry(self.base, 0, 3, 4, tree="C")]  # arrived last, but priority 0
        # Priority first; then the older tree A before B inside priority 1.
        self.assertEqual(self.order(*items), [4, 1, 2, 3])

    def test_tree_key_env_over_worktree_path(self):
        wt = "C:/proj/.claude/worktrees/foo"
        with_id = {"tree": "tree-7", "worktree": wt}
        self.assertEqual(heavy._tree_key(with_id), "tree-7")  # the tree id, not the path
        self.assertNotEqual(heavy._tree_key({"worktree": wt}), heavy._tree_key(with_id))
        # Without a tree id the key is the worktree, cut at `.claude/worktrees/<name>`.
        k = heavy._tree_key({"worktree": wt})
        self.assertEqual(heavy._tree_key({"worktree": wt + "/shell/src"}), k)
        self.assertNotEqual(heavy._tree_key({"worktree": "C:/proj/.claude/worktrees/bar"}), k)
        native = str(Path("C:/proj") / ".claude" / "worktrees" / "foo")
        nk = heavy._tree_key({"worktree": native})
        self.assertEqual(heavy._tree_key({"worktree": str(Path(native) / "shell")}), nk)
        # The record built at admission carries NUCLEOS_TREE_ID as `tree` (see Packet B2 step 2);
        # two records of one tree id share a key even from different directories.
        self.assertEqual(heavy._tree_key({"tree": "t", "worktree": "/a"}),
                         heavy._tree_key({"tree": "t", "worktree": "/b"}))


class ChildEnv(Base):
    def test_test_threads_exported_for_suite_not_over_explicit(self):
        env: dict = {}
        heavy.apply_test_threads(env, SUITE, 32, 4)
        self.assertEqual(env.get("NEXTEST_TEST_THREADS"), "8")  # 32 // 4
        self.assertEqual(env.get("RUST_TEST_THREADS"), "8")
        self.assertEqual(env.get("NUCLEOS_HEAVY_CPU_SHARE"), "8")
        # The share has a floor of 2.
        env = {}
        heavy.apply_test_threads(env, SUITE, 32, 40)
        self.assertEqual(env.get("NEXTEST_TEST_THREADS"), "2")
        # A variable the caller already set is never overridden.
        env = {"NEXTEST_TEST_THREADS": "3"}
        heavy.apply_test_threads(env, SUITE, 32, 4)
        self.assertEqual(env["NEXTEST_TEST_THREADS"], "3")
        env = {"RUST_TEST_THREADS": "5"}
        heavy.apply_test_threads(env, SUITE, 32, 4)
        self.assertEqual(env["RUST_TEST_THREADS"], "5")
        # Only a full suite gets a share.
        for cls in ("cargo|check|ws|a|c", "cargo|nextest|nucleos-core|a|c",
                    "cargo|nextest|a+b|f|c", None):
            env = {}
            heavy.apply_test_threads(env, cls, 32, 4)
            self.assertEqual(env, {}, cls)

    def test_cpu_share_zero_turns_it_off(self):
        os.environ["NUCLEOS_HEAVY_CPU_SHARE"] = "0"
        env = {"NUCLEOS_HEAVY_CPU_SHARE": "0"}
        heavy.apply_test_threads(env, SUITE, 32, 4)
        self.assertNotIn("NEXTEST_TEST_THREADS", env)
        self.assertNotIn("RUST_TEST_THREADS", env)


class TargetSlots(Base):
    def test_default_derived_and_env_override(self):
        os.environ["NUCLEOS_HEAVY_FAKE_DISK_PCT"] = "50"
        with mock.patch.object(heavy.os, "cpu_count", return_value=32):
            self.assertEqual(heavy.target_slots(), 6)  # pool drive under 90% used
            self.assertIn("derived", heavy.target_slots_source())
            self.assertNotIn("env", heavy.target_slots_source())
        with mock.patch.object(heavy.os, "cpu_count", return_value=4):
            self.assertEqual(heavy.target_slots(), 6)  # independent of the CPU count
        os.environ["NUCLEOS_HEAVY_FAKE_DISK_PCT"] = "90"
        with mock.patch.object(heavy.os, "cpu_count", return_value=64):
            self.assertEqual(heavy.target_slots(), 5)  # pool drive 90% or more used
        os.environ["NUCLEOS_HEAVY_TARGET_SLOTS"] = "3"
        with mock.patch.object(heavy.os, "cpu_count", return_value=32):
            self.assertEqual(heavy.target_slots(), 3)
            self.assertIn("env NUCLEOS_HEAVY_TARGET_SLOTS=3", heavy.target_slots_source())


class Status(Base):
    def run_status(self, **extra) -> str:
        env = {k: v for k, v in os.environ.items() if not k.startswith("NUCLEOS_HEAVY")}
        env["NUCLEOS_HEAVY_DIR"] = str(self.tmp)
        env.update(extra)
        cp = subprocess.run([sys.executable, str(HEAVY_PY), "status"], env=env, cwd=str(ROOT),
                            capture_output=True, text=True, timeout=60)
        self.assertEqual(cp.returncode, 0, cp.stderr)
        self.assertNotIn("Traceback", cp.stderr)
        return cp.stdout

    def test_status_prints_derived_values(self):
        out = self.run_status()
        self.assertRegex(out, r"suites: 0 held\s+\(cap \d+: (?:default|ram-limited)\)")
        self.assertRegex(out, r"ceiling: \d+ \(derived\)")
        self.assertRegex(out, r"settle: \d+(\.\d+)?s")
        self.assertRegex(out, r"cpu share: \d+")
        self.assertRegex(out, r"target slots: \d+ \(source: derived\)")
        # Each value names where it came from once it is pinned.
        out = self.run_status(NUCLEOS_HEAVY_SUITE_CAP="5", NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS="6",
                              NUCLEOS_HEAVY_SETTLE_S="2", NUCLEOS_HEAVY_TARGET_SLOTS="3")
        self.assertRegex(out, r"suites: 0 held\s+\(cap 5: env\)")
        self.assertRegex(out, r"ceiling: 6 \(env\)")
        self.assertRegex(out, r"settle: 2(\.0+)?s")
        self.assertRegex(out, r"target slots: 3 \(source: env")
        (self.tmp / "config.json").write_text('{"max_jobs": 3}', encoding="utf-8")
        out = self.run_status(NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS="6")
        self.assertRegex(out, r"ceiling: 3 \(file\)")  # config.json wins over the env


if __name__ == "__main__":
    unittest.main()
