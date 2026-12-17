#!/usr/bin/env python3
"""Broker wiring of lock-at-admission, queue dedup and the fast lane (spec
2026-12-06-broker-espera-agnostica 3.6 and 3.7, acceptance 15-17).

Hermetic, same fixture style as test_heavy_lock.py: state in a temp NUCLEOS_HEAVY_DIR, each
worktree a throwaway git repo, the "cargo" a fake launcher whose sleeper waits for a stop file.
Static admission with capacity 2, so exactly one regular cargo job (weight 2) fits. The disk is
faked through NUCLEOS_HEAVY_FAKE_DISK.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
HEAVY = ROOT / "scripts" / "heavy.py"

SLEEPER = r'''
import os, pathlib, sys, time

d = pathlib.Path(os.environ["SLEEPER_DIR"])
tag = sys.argv[-1]
if "metadata" in sys.argv[1:] or "clean" in sys.argv[1:]:
    sys.exit(0)
with open(d / "order.txt", "a") as f:
    f.write(tag + "\n")
(d / f"{tag}.start").write_text(str(os.getpid()))
while d.is_dir() and not ((d / f"{tag}.stop").exists() or (d / "all.stop").exists()):
    time.sleep(0.05)
code = d / f"{tag}.exit"
sys.exit(int(code.read_text()) if code.exists() else 0)
'''


def wait_for(pred, timeout: float = 120.0, step: float = 0.1) -> bool:
    deadline = time.time() + timeout
    while time.time() < deadline:
        if pred():
            return True
        time.sleep(step)
    return pred()


def git(repo: Path, *args: str) -> None:
    subprocess.run(["git", "-C", str(repo), "-c", "user.name=t", "-c", "user.email=t@t",
                    "-c", "commit.gpgsign=false", *args], check=True, capture_output=True)


class WiringTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(os.path.realpath(tempfile.mkdtemp(prefix="heavy-w-")))
        self.state = self.tmp / "state"
        self.state.mkdir()
        self.d = self.tmp / "marks"
        self.d.mkdir()
        self.repo_a = self._repo("wt-a")
        self.repo_b = self._repo("wt-b")
        self.repo_c = self._repo("wt-c")
        self.procs: list[subprocess.Popen] = []
        sleeper = self.tmp / "sleeper.py"
        sleeper.write_text(SLEEPER, encoding="utf-8")
        if os.name == "nt":
            self.cargo = self.tmp / "cargo.cmd"
            self.cargo.write_text(
                f'@echo off\r\n"{sys.executable}" "{sleeper}" %*\r\nexit /b %ERRORLEVEL%\r\n',
                encoding="utf-8")
        else:
            self.cargo = self.tmp / "cargo"
            self.cargo.write_text(f'#!/bin/sh\nexec "{sys.executable}" "{sleeper}" "$@"\n',
                                  encoding="utf-8")
            self.cargo.chmod(0o755)
        self.addCleanup(self._teardown)

    def _repo(self, name: str) -> Path:
        path = self.tmp / name
        path.mkdir()
        git(path, "init", "-q")
        (path / "src.txt").write_text("one\n", encoding="utf-8")
        git(path, "add", "-A")
        git(path, "commit", "-q", "-m", "one")
        return path

    def _teardown(self) -> None:
        (self.d / "all.stop").write_text("x")
        for p in self.procs:
            try:
                p.communicate(timeout=30)
            except Exception:
                p.kill()
        shutil.rmtree(self.tmp, True)

    # ---- helpers -------------------------------------------------------------------
    def broker(self, tag: str, repo: Path, disk_busy: int = 10, **extra: str) -> subprocess.Popen:
        env = {k: v for k, v in os.environ.items() if not k.startswith(("NUCLEOS_HEAVY", "BASH_"))}
        env.update(
            NUCLEOS_HEAVY_LOCAL="1",
            NUCLEOS_HEAVY_DIR=str(self.state),
            NUCLEOS_HEAVY_CAPACITY="2",
            NUCLEOS_HEAVY_ADMISSION="static",
            NUCLEOS_HEAVY_POLL_S="0.1",
            NUCLEOS_HEAVY_FAILFIRST="0",
            NUCLEOS_HEAVY_FAKE_DISK=json.dumps({"busy_pct": disk_busy}),
            SLEEPER_DIR=str(self.d),
        )
        env.update(extra)
        p = subprocess.Popen(
            [sys.executable, str(HEAVY), "--prio", "1", "--kind", "cargo", "--",
             str(self.cargo), "check", tag],
            env=env, cwd=str(repo), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.procs.append(p)
        return p

    def history(self, tag: str, repo: Path, run_s: float, n: int = 3) -> None:
        row = {"kind": "cargo", "argv": [str(self.cargo), "check", tag],
               "worktree": str(repo), "run_s": run_s}
        with open(self.state / "log.jsonl", "a", encoding="utf-8") as f:
            f.write((json.dumps(row) + "\n") * n)

    def queue_files(self) -> list[Path]:
        q = self.state / "queue"
        return sorted(q.iterdir()) if q.exists() else []

    def waiter_files(self) -> list[Path]:
        return sorted(self.state.glob("wt/*.waiters/*"))

    def lock_pids(self) -> set[int]:
        out = set()
        for f in self.state.glob("wt/*.lock"):
            try:
                out.add(json.loads(f.read_text(encoding="utf-8"))["pid"])
            except (OSError, ValueError, KeyError):
                pass
        return out

    def attached(self) -> list[Path]:
        return sorted(self.state.glob("dedup/*.att/*"))

    def runs(self, tag: str) -> int:
        try:
            return (self.d / "order.txt").read_text().split().count(tag)
        except OSError:
            return 0

    def started(self, tag: str) -> bool:
        return (self.d / f"{tag}.start").exists()

    def assert_started(self, tag: str) -> None:
        self.assertTrue(wait_for(lambda: self.started(tag), 300), f"{tag} never started")

    def assert_stays_waiting(self, tag: str, secs: float = 2.0) -> None:
        time.sleep(secs)
        self.assertFalse(self.started(tag), f"{tag} started")

    def stop(self, tag: str) -> None:
        (self.d / f"{tag}.stop").write_text("x")

    def exit_code(self, p: subprocess.Popen) -> tuple[int, str]:
        _, err = p.communicate(timeout=300)
        return p.returncode, err

    # ---- lock at admission (acceptance 17) -----------------------------------------
    def test_queued_entry_holds_no_worktree_lock(self) -> None:
        a = self.broker("a", self.repo_a)
        self.assert_started("a")
        b = self.broker("b", self.repo_b)
        self.assertTrue(wait_for(lambda: len(self.queue_files()) == 1), "b never queued")
        time.sleep(1.0)
        self.assertEqual(len(self.lock_pids()), 1, "a queued entry took its worktree lock")
        self.assertNotIn(b.pid, self.lock_pids())
        self.stop("a")
        self.assert_started("b")
        self.assertEqual(len(self.lock_pids() - {a.pid}), 1, "b runs without its lock")
        self.stop("b")
        self.assertEqual(self.exit_code(a)[0], 0)
        self.assertEqual(self.exit_code(b)[0], 0)

    def test_same_worktree_waiter_runs_after_the_holder(self) -> None:
        a = self.broker("a", self.repo_a)
        self.assert_started("a")
        b = self.broker("b", self.repo_a)
        self.assertTrue(wait_for(lambda: len(self.waiter_files()) == 1), "b never waited")
        self.assert_stays_waiting("b")
        self.stop("a")
        self.assert_started("b")
        self.stop("b")
        self.assertEqual(self.exit_code(a)[0], 0)
        self.assertEqual(self.exit_code(b)[0], 0)

    # ---- dedup (acceptance 16) -----------------------------------------------------
    def test_identical_queued_request_attaches_and_gets_the_exit_code(self) -> None:
        (self.d / "same.exit").write_text("3")
        self.broker("block", self.repo_b)
        self.assert_started("block")
        first = self.broker("same", self.repo_a)
        self.assertTrue(wait_for(lambda: len(self.queue_files()) == 1), "never queued")
        second = self.broker("same", self.repo_a)
        self.assertTrue(wait_for(lambda: len(self.attached()) == 1), "never attached")
        self.assertEqual(len(self.queue_files()) + len(self.waiter_files()), 1)
        self.stop("block")
        self.assert_started("same")
        self.stop("same")
        self.assertEqual(self.exit_code(first)[0], 3)
        self.assertEqual(self.exit_code(second)[0], 3)
        self.assertEqual(self.runs("same"), 1)

    def test_changed_tree_supersedes_the_queued_entry(self) -> None:
        (self.d / "same.exit").write_text("3")
        self.broker("block", self.repo_b)
        self.assert_started("block")
        old = self.broker("same", self.repo_a)
        self.assertTrue(wait_for(lambda: len(self.queue_files()) == 1), "never queued")
        (self.repo_a / "src.txt").write_text("two\n", encoding="utf-8")
        new = self.broker("same", self.repo_a)
        self.assertTrue(
            wait_for(lambda: [f.name.rsplit("-", 1)[1] for f in self.queue_files()]
                     == [str(new.pid)]), "the old entry was not replaced")
        self.stop("block")
        self.assert_started("same")
        self.stop("same")
        self.assertEqual(self.exit_code(new)[0], 3)
        self.assertEqual(self.exit_code(old)[0], 3, "the old waiter gets the new run's result")
        self.assertEqual(self.runs("same"), 1)

    def test_running_entry_is_never_deduplicated(self) -> None:
        first = self.broker("same", self.repo_a)
        self.assert_started("same")
        second = self.broker("same", self.repo_a)
        self.assertTrue(wait_for(lambda: len(self.waiter_files()) == 1), "second never waited")
        self.assertEqual(self.attached(), [])
        self.stop("same")
        self.assertEqual(self.exit_code(first)[0], 0)
        self.assertEqual(self.exit_code(second)[0], 0)
        self.assertEqual(self.runs("same"), 2)

    # ---- fast lane (section 3.6, acceptance 15) ------------------------------------
    def test_fast_job_overtakes_a_queued_long_one_in_the_extra_slot(self) -> None:
        self.history("quick", self.repo_c, 2.0)
        self.history("quick2", self.repo_a, 2.0)
        self.broker("long", self.repo_a)
        self.assert_started("long")
        self.broker("slow", self.repo_b)
        self.assertTrue(wait_for(lambda: len(self.queue_files()) == 1), "slow never queued")
        quick = self.broker("quick", self.repo_c)
        self.assert_started("quick")
        self.assertFalse(self.started("slow"))
        # One reserved slot only: a second fast job waits.
        self.stop("long")
        self.assert_started("slow")  # the fast job does not count against the regular slot
        self.broker("quick2", self.repo_a)
        self.assert_stays_waiting("quick2")
        self.stop("quick")
        self.assertEqual(self.exit_code(quick)[0], 0)
        self.assert_started("quick2")

    def test_busy_disk_closes_the_fast_slot(self) -> None:
        self.history("quick", self.repo_c, 2.0)
        self.broker("long", self.repo_a)
        self.assert_started("long")
        self.broker("quick", self.repo_c, disk_busy=95)
        self.assert_stays_waiting("quick")
        self.stop("long")
        self.assert_started("quick")

    def test_too_few_samples_or_a_long_history_stays_in_the_normal_lane(self) -> None:
        self.history("few", self.repo_b, 2.0, n=2)
        self.history("heavy", self.repo_c, 600.0)
        self.broker("long", self.repo_a)
        self.assert_started("long")
        self.broker("few", self.repo_b)
        self.broker("heavy", self.repo_c)
        self.assert_stays_waiting("few")
        self.assertFalse(self.started("heavy"))


if __name__ == "__main__":
    unittest.main()
