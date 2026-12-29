#!/usr/bin/env python3
"""The silent, open-ended wait: no deadline unless the caller asked for one, one line on entering
the queue and one on admission, an explicit error when the broker is dead, and `status` still
saying where each waiter stands and why."""

from __future__ import annotations

import contextlib
import io
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
from test_heavy_runtime import HEAVY, ROOT, clean_env, run_broker  # noqa: E402
from test_heavy_timeout_log import load_heavy  # noqa: E402

TWO_HOURS = 2 * 3600.0


class SimClock:
    """Stands in for the `time` module inside heavy.py: `sleep` advances the clock at once.
    `after(seconds, fn)` runs `fn` once the simulated clock has moved that far."""

    def __init__(self) -> None:
        self.start = time.time()
        self.offset = 0.0
        self._due: list = []

    def __getattr__(self, name):
        return getattr(time, name)

    def time(self) -> float:
        return self.start + self.offset

    def monotonic(self) -> float:
        return time.monotonic() + self.offset

    def time_ns(self) -> int:
        return int(self.time() * 1e9)

    def after(self, seconds: float, fn) -> None:
        self._due.append((seconds, fn))

    def sleep(self, seconds: float) -> None:
        self.offset += seconds
        for item in [d for d in self._due if d[0] <= self.offset]:
            self._due.remove(item)
            item[1]()
        if self.offset > 20 * TWO_HOURS:
            raise AssertionError("the wait never ended")


class Base(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.mkdtemp(prefix="heavy-silent-")
        self.state = Path(self.tmp) / "state"
        self.state.mkdir()
        self.addCleanup(shutil.rmtree, self.tmp, True)
        env = {k: v for k, v in os.environ.items() if not k.startswith("NUCLEOS_HEAVY")}
        env.update({
            "NUCLEOS_HEAVY_LOCAL": "1", "NUCLEOS_HEAVY_DIR": str(self.state),
            "NUCLEOS_HEAVY_CAPACITY": "1", "NUCLEOS_HEAVY_POLL_S": "60",
        })
        patcher = mock.patch.dict(os.environ, env, clear=True)
        patcher.start()
        self.addCleanup(patcher.stop)
        self.heavy = load_heavy()

    def sleeper(self) -> subprocess.Popen:
        # Never exits on its own within a test run: the simulated clock runs on real CPU time, so a
        # short sleep could end under load and let the broker see the holder as dead. The cleanup
        # below kills it.
        p = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(86400)"])
        self.addCleanup(p.wait)
        self.addCleanup(p.kill)
        return p

    def record(self, pid: int, **extra) -> dict:
        rec = {"pid": pid, "ctime": self.heavy.proc_identity(pid)[1], "weight": 1, "prio": 1,
               "agent": "other", "worktree": "w", "argv": ["x"]}
        rec.update(extra)
        return rec

    def plant_holder(self) -> Path:
        """A live process holding the whole budget."""
        p = self.sleeper()
        held = self.state / "held" / str(p.pid)
        held.parent.mkdir(parents=True, exist_ok=True)
        held.write_text(json.dumps(self.record(p.pid)), encoding="utf-8")
        return held

    def plant_gate_lock(self, h: str) -> Path:
        p = self.sleeper()
        lock = self.heavy._lock_paths(self.state, h)[0]
        lock.parent.mkdir(parents=True, exist_ok=True)
        lock.write_text(json.dumps(self.record(p.pid, hold=True, acquired=time.time())),
                        encoding="utf-8")
        return lock

    def mine(self) -> dict:
        return self.record(os.getpid(), agent="me", argv=["y"])


class IndefiniteWaitTests(Base):
    def test_a_token_waiter_without_wait_max_outlasts_two_hours(self) -> None:
        held = self.plant_holder()
        clock = SimClock()
        clock.after(TWO_HOURS + 600, held.unlink)
        err = io.StringIO()
        cap = self.heavy.wait_max_s(None, "me")
        self.assertEqual(cap, float("inf"))
        with mock.patch.object(self.heavy, "time", clock), contextlib.redirect_stderr(err):
            admitted, waited = self.heavy.acquire_token(self.state, self.mine(), cap)
        self.assertTrue(admitted, err.getvalue())
        self.assertGreater(waited, TWO_HOURS)
        self.assertNotIn("TIMEOUT", err.getvalue())

    def test_an_agent_without_wait_max_waits_behind_a_gate(self) -> None:
        lock = self.plant_gate_lock("abc")
        clock = SimClock()
        clock.after(TWO_HOURS + 600, lock.unlink)
        err = io.StringIO()
        with mock.patch.object(self.heavy, "time", clock), contextlib.redirect_stderr(err):
            got, waited, _ = self.heavy.acquire_lock(
                self.state, "abc", self.mine(), float("inf"), fail_on_hold=True)
        self.assertTrue(got, err.getvalue())
        self.assertGreater(waited, TWO_HOURS)

    def test_an_explicit_wait_max_still_times_out(self) -> None:
        self.plant_holder()
        for opt, env in (("900", None), (None, "900")):
            with self.subTest(opt=opt, env=env):
                clock = SimClock()
                err = io.StringIO()
                extra = {"NUCLEOS_HEAVY_WAIT_MAX": env} if env else {}
                with mock.patch.dict(os.environ, extra), \
                        mock.patch.object(self.heavy, "time", clock), \
                        contextlib.redirect_stderr(err):
                    cap = self.heavy.wait_max_s(opt, "me")
                    admitted, waited = self.heavy.acquire_token(self.state, self.mine(), cap)
                self.assertFalse(admitted)
                self.assertGreaterEqual(waited, 900)
                self.assertLess(waited, TWO_HOURS)
                self.assertIn("QUEUE TIMEOUT (exit 75", err.getvalue())


class TwoLineTests(Base):
    def test_a_two_hour_token_wait_prints_one_line(self) -> None:
        held = self.plant_holder()
        clock = SimClock()
        clock.after(TWO_HOURS, held.unlink)
        err = io.StringIO()
        with mock.patch.object(self.heavy, "time", clock), contextlib.redirect_stderr(err):
            self.heavy.NOTICE.reset()
            self.heavy.acquire_token(self.state, self.mine(), float("inf"))
            self.heavy.NOTICE.admitted()
        lines = err.getvalue().splitlines()
        self.assertEqual(len(lines), 2, lines)
        self.assertIn("heavy: queued", lines[0])
        self.assertIn("heavy: admitted after", lines[1])

    def test_lock_then_token_still_prints_one_queued_line(self) -> None:
        lock = self.plant_gate_lock("abc")
        held = self.plant_holder()
        clock = SimClock()
        clock.after(600, lock.unlink)
        clock.after(1800, held.unlink)
        err = io.StringIO()
        with mock.patch.object(self.heavy, "time", clock), contextlib.redirect_stderr(err):
            self.heavy.NOTICE.reset()
            self.heavy.acquire_lock(self.state, "abc", self.mine(), float("inf"))
            self.heavy.acquire_token(self.state, self.mine(), float("inf"))
            self.heavy.NOTICE.admitted()
        text = err.getvalue()
        self.assertEqual(text.count("heavy: queued"), 1, text)
        self.assertEqual(text.count("heavy: admitted"), 1, text)
        self.assertEqual(len(text.splitlines()), 2, text)

    def test_an_immediate_admission_prints_nothing(self) -> None:
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            self.heavy.NOTICE.reset()
            admitted, _ = self.heavy.acquire_token(self.state, self.mine(), float("inf"))
            self.heavy.NOTICE.admitted()
        self.assertTrue(admitted)
        self.assertEqual(err.getvalue(), "")

    def test_a_real_waiter_prints_one_queued_and_one_admitted_line(self) -> None:
        held = self.plant_holder()
        env = clean_env(str(self.state), NUCLEOS_HEAVY_CAPACITY="1", NUCLEOS_HEAVY_POLL_S="0.1")
        log = Path(self.tmp) / "waiter.err"  # a file, so the test can read it while the waiter runs
        with log.open("w", encoding="utf-8") as sink:
            p = subprocess.Popen(
                [sys.executable, str(HEAVY), "--kind", "node", "--", sys.executable, "-c", "pass"],
                env=env, cwd=str(ROOT), stdout=subprocess.DEVNULL, stderr=sink, text=True)
        self.addCleanup(p.wait)
        self.addCleanup(p.kill)
        # The queue entry is written before the line, so only the line proves the waiter has waited:
        # releasing on the entry alone lets a loaded machine admit it without ever saying "queued".
        deadline = time.time() + 60
        while ("heavy: queued" not in log.read_text(encoding="utf-8", errors="replace")
               and p.poll() is None and time.time() < deadline):
            time.sleep(0.05)
        time.sleep(1.0)  # several more polls: a repeated line would show up
        held.unlink()
        p.wait(timeout=60)
        err = log.read_text(encoding="utf-8", errors="replace")
        self.assertEqual(p.returncode, 0, err)
        self.assertEqual(err.count("heavy: queued"), 1, err)
        self.assertEqual(err.count("heavy: admitted"), 1, err)
        self.assertNotIn("heavy: waiting", err)


class DeadBrokerTests(Base):
    def wedged(self, clock: SimClock, healthy_entries: int = 0):
        """A Mutex that works `healthy_entries` times and is then busy for ever."""
        heavy = self.heavy
        real = heavy.Mutex
        left = [healthy_entries]

        class Wedged:
            def __init__(self, directory, *a, **kw):
                self.inner = real(directory, *a, **kw)

            def __enter__(self):
                if left[0] > 0:
                    left[0] -= 1
                    return self.inner.__enter__()
                clock.sleep(30)
                raise heavy.MutexBusy("broker mutex busy")

            def __exit__(self, *exc):
                return self.inner.__exit__(*exc)

        return Wedged

    def test_a_waiter_whose_broker_dies_raises_broker_dead(self) -> None:
        for healthy in (0, 1):
            with self.subTest(healthy=healthy):
                clock = SimClock()
                with mock.patch.object(self.heavy, "time", clock), \
                        mock.patch.object(self.heavy, "Mutex", self.wedged(clock, healthy)), \
                        contextlib.redirect_stderr(io.StringIO()):
                    # With a free budget the head takes the Mutex on its next poll.
                    with self.assertRaises(self.heavy.BrokerDead):
                        self.heavy.acquire_token(self.state, self.mine(), float("inf"))
                self.assertGreaterEqual(clock.offset, 300)
                self.assertLess(clock.offset, TWO_HOURS)

    def test_a_lock_waiter_whose_broker_is_dead_raises_broker_dead(self) -> None:
        clock = SimClock()
        with mock.patch.object(self.heavy, "time", clock), \
                mock.patch.object(self.heavy, "Mutex", self.wedged(clock)):
            with self.assertRaises(self.heavy.BrokerDead):
                self.heavy.acquire_lock(self.state, "abc", self.mine(), float("inf"))

    def _attempt(self, error: Exception):
        started: list = []

        def fake_run_child(argv, env, job, **kw):
            started.append(list(argv))
            return 0, {"compiled": False, "test_failed": False, "compile_error": False}

        def boom(*a, **kw):
            raise error

        err = io.StringIO()
        with mock.patch.object(self.heavy, "acquire_token", boom), \
                mock.patch.object(self.heavy, "run_child", fake_run_child), \
                contextlib.redirect_stderr(err):
            code = self.heavy._broker_attempt(["--kind", "node", "--", "npm", "test"])
        return code, started, err.getvalue()

    def test_a_dead_broker_exits_with_its_own_error_and_runs_nothing(self) -> None:
        for error in (self.heavy.BrokerDead("mutex busy for 300s"),
                      self.heavy.MutexBusy("broker mutex busy")):
            with self.subTest(error=type(error).__name__):
                code, started, err = self._attempt(error)
                self.assertEqual(code, self.heavy.EXIT_BROKER_DEAD, err)
                self.assertNotEqual(code, self.heavy.EXIT_QUEUE_TIMEOUT)
                self.assertEqual(started, [])
                self.assertIn("BROKER DEAD", err)
                self.assertNotIn("QUEUE TIMEOUT", err)


class StatusTests(Base):
    def test_status_shows_each_waiter_position_and_reason(self) -> None:
        self.plant_holder()
        queue = self.state / "queue"
        queue.mkdir(parents=True)
        for i, extra in enumerate(({"wait_why": ["suite_cap"]}, {})):
            p = self.sleeper()
            rec = self.record(p.pid, argv=[f"waiter{i}"], **extra)
            (queue / f"1-{time.time_ns() + i}-{p.pid}").write_text(
                json.dumps(rec), encoding="utf-8")
        cp = run_broker(["status"], clean_env(str(self.state), NUCLEOS_HEAVY_CAPACITY="1"))
        self.assertEqual(cp.returncode, 0, cp.stderr)
        first = next(line for line in cp.stdout.splitlines() if "waiter0" in line)
        second = next(line for line in cp.stdout.splitlines() if "waiter1" in line)
        self.assertIn("pos=1", first)
        self.assertIn("why=suite_cap", first)
        self.assertIn("pos=2", second)
        self.assertIn("why=behind_head", second)


if __name__ == "__main__":
    unittest.main()
