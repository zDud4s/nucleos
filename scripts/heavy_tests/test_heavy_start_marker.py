#!/usr/bin/env python3
"""The start marker `scripts/heavy.py` shares with the verify executor.

The executor exports NUCLEOS_START_MARKER (a base path) and NUCLEOS_START_GUARD (its warm sweep's
removal guard). The broker writes `<base>.seen` when a command enters the queue and
`<base>.started` when it admits it, then waits for the guard to be gone before it spawns the
command; with no variable, or no way to write, it runs the command as it always did.
Hermetic: state lives in a temp NUCLEOS_HEAVY_DIR and the commands are plain python one-liners.
"""

from __future__ import annotations

import importlib.util
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
HEAVY = ROOT / "scripts" / "heavy.py"


def load_heavy():
    spec = importlib.util.spec_from_file_location("heavy_under_test", HEAVY)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def clean_env(tmp: str) -> dict:
    env = dict(os.environ)
    for key in list(env):
        if key.startswith("NUCLEOS_HEAVY") or key.startswith("NUCLEOS_START"):
            env.pop(key)
    env["NUCLEOS_HEAVY_DIR"] = str(Path(tmp) / "state")
    env["NUCLEOS_HEAVY_LOCAL"] = "1"
    return env


def broker(env: dict, code: str) -> list[str]:
    return [sys.executable, str(HEAVY), "--prio", "1", "--agent", "main", "--",
            sys.executable, "-c", code]


class StartMarkerTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.mkdtemp(prefix="heavy-start-")
        self.base = Path(self.tmp) / "marks" / "unit-1"
        self.guard = Path(self.tmp) / "marks" / "wt.removing"

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    def test_the_command_sees_both_marks_when_it_spawns(self) -> None:
        env = clean_env(self.tmp)
        env["NUCLEOS_START_MARKER"] = str(self.base)
        env["NUCLEOS_START_GUARD"] = str(self.guard)
        code = (
            "import os, sys; b = os.environ['NUCLEOS_START_MARKER'];"
            "print(os.path.exists(b + '.seen'), os.path.exists(b + '.started'))"
        )
        proc = subprocess.run(broker(env, code), env=env, capture_output=True, text=True,
                              timeout=60, cwd=str(ROOT))
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertIn("True True", proc.stdout)

    def test_without_the_variables_the_command_runs_and_nothing_is_written(self) -> None:
        env = clean_env(self.tmp)
        proc = subprocess.run(broker(env, "print('child-ok')"), env=env, capture_output=True,
                              text=True, timeout=60, cwd=str(ROOT))
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertIn("child-ok", proc.stdout)
        self.assertFalse(self.base.parent.exists())

    def test_an_unwritable_marker_still_runs_the_command(self) -> None:
        env = clean_env(self.tmp)
        blocker = Path(self.tmp) / "blocker"
        blocker.write_text("a file, not a directory")
        env["NUCLEOS_START_MARKER"] = str(blocker / "unit-1")
        proc = subprocess.run(broker(env, "print('child-ok')"), env=env, capture_output=True,
                              text=True, timeout=60, cwd=str(ROOT))
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertIn("child-ok", proc.stdout)

    def test_a_failed_started_write_withdraws_the_seen_mark(self) -> None:
        heavy = load_heavy()
        self.base.parent.mkdir(parents=True)
        Path(str(self.base) + ".seen").write_text("")
        # A directory where `.started` should be makes the create fail.
        Path(str(self.base) + ".started").mkdir()
        os.environ["NUCLEOS_START_MARKER"] = str(self.base)
        try:
            heavy.mark_started()
        finally:
            os.environ.pop("NUCLEOS_START_MARKER", None)
        self.assertFalse(Path(str(self.base) + ".seen").exists())

    def test_a_hold_worktree_session_writes_no_mark(self) -> None:
        heavy = load_heavy()
        os.environ["NUCLEOS_START_MARKER"] = str(self.base)
        try:
            heavy.mark_seen(held=True)
            heavy.mark_started(held=True)
        finally:
            os.environ.pop("NUCLEOS_START_MARKER", None)
        self.assertFalse(self.base.parent.exists())

    def test_the_command_does_not_spawn_while_the_removal_guard_is_up(self) -> None:
        env = clean_env(self.tmp)
        env["NUCLEOS_START_MARKER"] = str(self.base)
        env["NUCLEOS_START_GUARD"] = str(self.guard)
        ran = Path(self.tmp) / "ran.txt"
        self.guard.parent.mkdir(parents=True)
        # The guard names a live process (this one), as the daemon's sweep does.
        self.guard.write_text(str(os.getpid()))
        code = f"open({str(ran)!r}, 'w').write('x')"
        proc = subprocess.Popen(broker(env, code), env=env, stdout=subprocess.PIPE,
                                stderr=subprocess.STDOUT, text=True, cwd=str(ROOT))
        try:
            started = Path(str(self.base) + ".started")
            deadline = time.time() + 30
            while not started.exists() and time.time() < deadline:
                time.sleep(0.05)
            self.assertTrue(started.exists(), "the broker never admitted the command")
            time.sleep(1.0)
            self.assertIsNone(proc.poll(), "the broker did not wait for the guard")
            self.assertFalse(ran.exists(), "the command spawned while the guard was up")
            load_heavy()._unlink(self.guard)  # the waiting broker may be reading it
            out, _ = proc.communicate(timeout=60)
            self.assertEqual(proc.returncode, 0, out)
            self.assertTrue(ran.exists())
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.communicate(timeout=30)

    def test_a_guard_left_by_a_dead_process_does_not_hold_the_command(self) -> None:
        heavy = load_heavy()
        dead = subprocess.Popen([sys.executable, "-c", "pass"])
        dead.wait()
        self.guard.parent.mkdir(parents=True)
        self.guard.write_text(str(dead.pid))
        os.environ["NUCLEOS_START_MARKER"] = str(self.base)
        os.environ["NUCLEOS_START_GUARD"] = str(self.guard)
        try:
            began = time.time()
            heavy.mark_started()
            self.assertLess(time.time() - began, 10)
        finally:
            os.environ.pop("NUCLEOS_START_MARKER", None)
            os.environ.pop("NUCLEOS_START_GUARD", None)
        self.assertTrue(Path(str(self.base) + ".started").exists())

    def test_mark_started_returns_once_a_live_guard_is_lowered(self) -> None:
        heavy = load_heavy()
        self.guard.parent.mkdir(parents=True)
        self.guard.write_text(str(os.getpid()))
        os.environ["NUCLEOS_START_MARKER"] = str(self.base)
        os.environ["NUCLEOS_START_GUARD"] = str(self.guard)
        lower = threading.Timer(0.6, lambda: heavy._unlink(self.guard))
        lower.start()
        try:
            began = time.time()
            heavy.mark_started()
            waited = time.time() - began
        finally:
            lower.cancel()
            os.environ.pop("NUCLEOS_START_MARKER", None)
            os.environ.pop("NUCLEOS_START_GUARD", None)
        self.assertGreaterEqual(waited, 0.5)
        self.assertFalse(self.guard.exists())

    def _mark_started_with_guard(self, heavy, content: str, wait_s: str = "1"):
        self.guard.parent.mkdir(parents=True, exist_ok=True)
        self.guard.write_text(content)
        os.environ["NUCLEOS_START_MARKER"] = str(self.base)
        os.environ["NUCLEOS_START_GUARD"] = str(self.guard)
        os.environ["NUCLEOS_START_GUARD_WAIT_S"] = wait_s
        try:
            return heavy.mark_started()
        finally:
            for key in ("NUCLEOS_START_MARKER", "NUCLEOS_START_GUARD",
                        "NUCLEOS_START_GUARD_WAIT_S"):
                os.environ.pop(key, None)

    def test_a_guard_still_up_at_the_deadline_asks_for_a_retry(self) -> None:
        heavy = load_heavy()
        result = self._mark_started_with_guard(heavy, str(os.getpid()))
        self.assertEqual(result, heavy.EXIT_QUEUE_TIMEOUT)

    def test_a_guard_of_a_missing_process_lets_the_command_run(self) -> None:
        heavy = load_heavy()
        self.assertIsNone(self._mark_started_with_guard(heavy, "999999999", "5"))

    def test_a_reused_pid_with_another_creation_time_is_not_a_live_guard(self) -> None:
        heavy = load_heavy()
        alive, ctime = heavy.proc_identity(os.getpid())
        if ctime is None:
            self.skipTest("no process creation time on this platform")
        began = time.time()
        result = self._mark_started_with_guard(heavy, f"{os.getpid()} {ctime + 1}", "30")
        self.assertIsNone(result)
        self.assertLess(time.time() - began, 10)

    def test_a_guard_with_the_right_creation_time_is_live(self) -> None:
        heavy = load_heavy()
        alive, ctime = heavy.proc_identity(os.getpid())
        if ctime is None:
            self.skipTest("no process creation time on this platform")
        result = self._mark_started_with_guard(heavy, f"{os.getpid()} {ctime}")
        self.assertEqual(result, heavy.EXIT_QUEUE_TIMEOUT)

    def test_a_pid_only_guard_keeps_the_pid_only_check(self) -> None:
        heavy = load_heavy()
        self.assertEqual(self._mark_started_with_guard(heavy, str(os.getpid())),
                         heavy.EXIT_QUEUE_TIMEOUT)

    def test_when_neither_mark_can_be_changed_the_command_does_not_run(self) -> None:
        heavy = load_heavy()
        self.base.parent.mkdir(parents=True)
        # Directories where both files should be: `.started` cannot be created and `.seen`
        # cannot be unlinked, so the job would run looking queued.
        Path(str(self.base) + ".started").mkdir()
        seen = Path(str(self.base) + ".seen")
        seen.mkdir()
        (seen / "pin").write_text("")
        os.environ["NUCLEOS_START_MARKER"] = str(self.base)
        try:
            result = heavy.mark_started()
        finally:
            os.environ.pop("NUCLEOS_START_MARKER", None)
        self.assertEqual(result, heavy.EXIT_QUEUE_TIMEOUT)


if __name__ == "__main__":
    unittest.main()
