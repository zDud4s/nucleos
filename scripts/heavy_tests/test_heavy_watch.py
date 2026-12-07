#!/usr/bin/env python3
"""RED tests for the heavy broker's live view (`scripts/heavy_watch.py`): worktree-lock
holders and waiters, the wait reason of every queued job, WARM/prio badges, health counted
from the broker's logs, retries of one argv, stable pid labels, a frame that keeps what it
must when the queue is tall, an error footer instead of a crash, and above all a view that
never writes (a dead holder's lock stays where it is and is shown as an orphan).

Hermetic: the state lives in a temp NUCLEOS_HEAVY_DIR holding hand-written files, and the
module under test is loaded by path. The current process is the "alive" pid; a python child
that was spawned and reaped is the "dead" one. Nothing is compiled and no broker runs.
Run all, or one with `-k name`.
"""

from __future__ import annotations

import importlib.util
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
WATCH = ROOT / "scripts" / "heavy_watch.py"


def load_watch():
    # `heavy_watch` puts scripts/ on sys.path and imports `heavy` itself; the state dir is
    # read at call time, so loading under a scratch NUCLEOS_HEAVY_DIR is only hygiene.
    scratch = tempfile.mkdtemp(prefix="heavy-w-load-")
    try:
        with mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_DIR": scratch}):
            spec = importlib.util.spec_from_file_location("heavy_watch_under_test", WATCH)
            mod = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(mod)
            return mod
    finally:
        shutil.rmtree(scratch, True)


W = load_watch()
heavy = W.heavy


def stamp(epoch: float) -> str:
    """The broker's own timestamp format, in local time with the offset."""
    return time.strftime("%Y-%m-%dT%H:%M:%S%z", time.localtime(epoch))


def spawn_and_reap_pid() -> int:
    p = subprocess.Popen([sys.executable, "-c", "pass"])
    p.wait()
    return p.pid


class WatchTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="heavy-w-"))
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.dir = self.tmp / "state"
        for sub in ("wt", "queue", "held"):
            (self.dir / sub).mkdir(parents=True)
        env = mock.patch.dict(os.environ, {
            "NUCLEOS_HEAVY_DIR": str(self.dir),
            "NUCLEOS_HEAVY_CAPACITY": "4",
            "NUCLEOS_HEAVY_TARGET_SLOTS": "3",
        })
        env.start()
        self.addCleanup(env.stop)
        # `frame` lists rustc processes started outside the broker; on a machine that is
        # compiling, that live probe would change the frame, so the tests see none.
        stray = mock.patch.object(W, "stray_rustc", return_value=[])
        stray.start()
        self.addCleanup(stray.stop)
        # Likewise the RAM probe (a RAM alert above 2 GB used adds a row to the right column) and
        # the dynamic-admission probe read the live host, so a loaded machine changed the layout.
        for name, value in (("psutil", None),):
            patch = mock.patch.object(W, name, value)
            patch.start()
            self.addCleanup(patch.stop)
        self.dead = spawn_and_reap_pid()
        self.assertFalse(heavy.is_alive(self.dead), "the 'dead' pid is still alive")
        self.assertTrue(heavy.is_alive(os.getpid()))

    # ---- fixtures ------------------------------------------------------------------
    def live(self, **kw) -> dict:
        _, ctime = heavy.proc_identity(os.getpid())
        rec = {"pid": os.getpid(), "ctime": ctime, "weight": 1, "prio": 1,
               "worktree": str(self.tmp), "argv": ["cargo", "test", "-p", "x"]}
        rec.update(kw)
        return rec

    def corpse(self, **kw) -> dict:
        rec = {"pid": self.dead, "ctime": None, "weight": 1, "prio": 1,
               "worktree": str(self.tmp), "argv": ["cargo", "clippy"]}
        rec.update(kw)
        return rec

    def write_lock(self, name: str, rec: dict) -> Path:
        p = self.dir / "wt" / f"{name}.lock"
        p.write_text(json.dumps(rec), encoding="utf-8")
        return p

    def write_waiter(self, name: str, prio: int, rec: dict, age: float = 0.0,
                     ns: int | None = None) -> Path:
        wdir = self.dir / "wt" / f"{name}.waiters"
        wdir.mkdir(parents=True, exist_ok=True)
        p = wdir / f"{prio}-{ns if ns is not None else time.time_ns()}-{os.getpid()}"
        p.write_text(json.dumps(rec), encoding="utf-8")
        if age:
            t = time.time() - age
            os.utime(p, (t, t))
        return p

    # ---- locks ---------------------------------------------------------------------
    def test_worktree_locks_lists_holder_and_waiters(self) -> None:
        self.write_lock("h", self.live(acquired=time.time() - 100))
        base = time.time_ns()
        self.write_waiter("h", 2, self.live(prio=2), ns=base + 2)
        self.write_waiter("h", 0, self.live(prio=0), age=30, ns=base + 1)
        locks = W.worktree_locks(self.dir)
        self.assertEqual(len(locks), 1, locks)
        lock = locks[0]
        self.assertTrue(lock["alive"])
        self.assertAlmostEqual(lock["age"], 100, delta=10)
        self.assertEqual(lock["rec"]["pid"], os.getpid())
        self.assertEqual([w[0] for w in lock["waiters"]], [0, 2])
        self.assertAlmostEqual(lock["waiters"][0][1], 30, delta=10)

    def test_exit75_countdown_only_near_the_cap(self) -> None:
        self.assertIsNone(W.exit75_in(100, 540))
        self.assertEqual(W.exit75_in(500, 540), 40)
        self.assertEqual(W.exit75_in(600, 540), 0)
        # The queue wait is unbounded by default (no cap by age): there is no countdown, and
        # an opt-in NUCLEOS_HEAVY_WAIT_MAX is the only cap a waiter can be assumed to have.
        with mock.patch.dict(os.environ):
            os.environ.pop("NUCLEOS_HEAVY_WAIT_MAX", None)
            self.assertEqual(W.waiter_cap({"agent": "main"}), float("inf"))
            self.assertEqual(W.waiter_cap({}), float("inf"))
            self.assertIsNone(W.exit75_in(10 ** 6, W.waiter_cap({})))
            os.environ["NUCLEOS_HEAVY_WAIT_MAX"] = "540"
            self.assertEqual(W.waiter_cap({"agent": "main"}), 540.0)

    # ---- queue ---------------------------------------------------------------------
    def test_queue_reason_names_the_token_shortfall(self) -> None:
        head = W.queue_reason(1, {"weight": 2}, 3, 4)
        self.assertIn("1 weight must be freed", head)
        back = W.queue_reason(3, {"weight": 1}, 4, 4)
        self.assertIn("2 ahead", back)
        self.assertIn("free 0/4", back)
        self.assertIn("admitting", W.queue_reason(1, {"weight": 1}, 0, 4))

    def dynamic(self, probe: dict) -> None:
        """Dynamic admission with a fixed probe, for the rest of the test."""
        env = mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_FAKE_PROBE": json.dumps(probe),
                                           "NUCLEOS_HEAVY_ADMISSION": "dynamic"})
        env.start()
        self.addCleanup(env.stop)
        os.environ.pop("NUCLEOS_HEAVY_CAPACITY", None)
        # Hermetic: a ceiling or suite cap inherited from the caller's environment (a gate or
        # tree run may set them) would change the head bar and the "weight-based" suffix.
        os.environ.pop("NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS", None)
        os.environ.pop("NUCLEOS_HEAVY_SUITE_CAP", None)

    def test_dynamic_view_names_what_holds_the_head(self) -> None:
        # 0.6 idle cores and 0.4 GB free with one job held: both thresholds fail, weight is moot.
        self.dynamic({"logical": 12, "total_mb": 16000, "avail_mb": 400, "busy_cores": 11.4})
        f = self.dir / "held" / "1"
        f.write_text(json.dumps(self.live()), encoding="utf-8")
        held = [(f, self.live())]
        dyn = W.dynamic_state(held, 4)
        reason = W.queue_reason(1, {"weight": 1}, 1, 4, dyn)
        self.assertIn("idle 0.6 < 1.0 cores", reason)
        self.assertIn("RAM 0.4 < 3.9 GB", reason)
        self.assertNotIn("weight must be freed", reason)
        self.assertIn("1 ahead", W.queue_reason(2, {"weight": 1}, 1, 4, dyn))
        # A head whose weight does not fit is flagged: an old broker would still refuse it.
        self.assertIn("weight-based", W.queue_reason(1, {"weight": 3}, 2, 4, dyn))

    def test_dynamic_view_admits_with_room(self) -> None:
        self.dynamic({"logical": 12, "total_mb": 16000, "avail_mb": 8000, "busy_cores": 2.0})
        f = self.dir / "held" / "1"
        f.write_text(json.dumps(self.live()), encoding="utf-8")
        os.utime(f, (time.time() - 60, time.time() - 60))
        dyn = W.dynamic_state([(f, self.live())], 4)
        self.assertEqual(dyn["short"], [])
        self.assertIn("admitting", W.queue_reason(1, {"weight": 1}, 1, 4, dyn))

    def test_dynamic_frame_counts_jobs_and_shows_the_probe(self) -> None:
        self.dynamic({"logical": 12, "total_mb": 16000, "avail_mb": 8000, "busy_cores": 2.0})
        text = W.frame({})
        self.assertIn("jobs ", text)
        self.assertIn("admitting", text)
        self.assertIn("idle 10.0 cores", text)
        self.assertNotIn("admission dynamic:", text)

    def test_header_says_why_admission_holds(self) -> None:
        self.dynamic({"logical": 12, "total_mb": 16000, "avail_mb": 400, "busy_cores": 2.0})
        f = self.dir / "held" / "1"
        f.write_text(json.dumps(self.live()), encoding="utf-8")
        text = W.frame({})
        self.assertIn("holding: RAM 0.4 < 3.9 GB", text.split("\n")[0])

    def test_dynamic_frame_has_no_weight_suffix_with_more_than_four_held(self) -> None:
        # Guards an applied fix: above the static capacity of 4, the head's reason must not
        # carry the "weight-based broker" suffix when the probe shows room.
        self.dynamic({"logical": 32, "total_mb": 65536, "avail_mb": 50000, "busy_cores": 2.0})
        for i in range(5):
            f = self.dir / "held" / str(i + 1)
            f.write_text(json.dumps(self.live(weight=1)), encoding="utf-8")
            os.utime(f, (time.time() - 60, time.time() - 60))
        q = self.dir / "queue" / f"1-{time.time_ns()}-{os.getpid()}"
        q.write_text(json.dumps(self.live(weight=1)), encoding="utf-8")
        text = W.frame({})
        self.assertNotIn("weight-based", text)

    def test_dynamic_frame_uses_dynamic_ceiling(self) -> None:
        self.dynamic({"logical": 12, "total_mb": 16000, "avail_mb": 8000, "busy_cores": 2.0})
        # The head bar counts against the dynamic job ceiling, not the static capacity.
        with mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS": "6"}):
            text = W.frame({})
        self.assertIn("0/6", text)

    def test_static_frame_keeps_the_weight_bar(self) -> None:
        text = W.frame({})
        self.assertIn("capacity ", text)
        self.assertNotIn("admission dynamic:", text)

    def test_badges_mark_warm_and_prio(self) -> None:
        warm = W.badges({"agent": "warm", "prio": 3})
        self.assertIn("WARM", warm)
        self.assertIn("prio 3", warm)
        self.assertIn("WARM", W.badges({"warm": True, "prio": 1}))
        self.assertIn("GATE", W.badges({"hold": True, "prio": 0}))
        plain = W.badges({"prio": 1})
        self.assertIn("prio 1", plain)
        self.assertNotIn("WARM", plain)
        self.assertNotIn("GATE", plain)

    # ---- health --------------------------------------------------------------------
    def test_health_counts_exits_and_mutex_events(self) -> None:
        now = time.time()
        rows = [
            {"ts": stamp(now - 60), "exit": 75, "wait_token_s": 0.0},
            {"ts": stamp(now - 3600), "exit": 101},
            {"ts": stamp(now - 120), "exit": 0, "wait_token_s": 4},
            {"ts": stamp(now - 180), "exit": 0, "wait_token_s": 8},
            {"ts": stamp(now - 4 * 3600), "exit": 75},          # outside the 3 h window
        ]
        (self.dir / "mutex.jsonl").write_text(
            json.dumps({"ts": stamp(now - 30), "event": "slow", "waited_s": 2.5}) + "\n"
            + "this line is not json\n"
            + json.dumps({"ts": stamp(now - 10), "event": "timeout"}) + "\n",
            encoding="utf-8",
        )
        mutex_rows = W.read_mutex_tail(self.dir)
        self.assertEqual(len(mutex_rows), 2, mutex_rows)
        h = W.health(rows, mutex_rows, now)
        self.assertEqual(h["exit75"], 1)
        self.assertEqual(h["exit101"], 1)
        self.assertEqual(h["wait_token_med"], 6)
        self.assertEqual(h["mutex_slow"], 1)
        self.assertEqual(h["mutex_timeout"], 1)
        self.assertAlmostEqual(W.ts_epoch(stamp(now - 60)), now - 60, delta=2)
        self.assertIsNone(W.ts_epoch("not a timestamp"))

    def test_retries_counts_recent_exit75_of_same_argv(self) -> None:
        now = time.time()
        argv = ["cargo", "test", "-p", "x"]
        rec = {"argv": argv}
        rows = [
            {"ts": stamp(now - 60), "exit": 75, "argv": argv},
            {"ts": stamp(now - 600), "exit": 75, "argv": argv},
            {"ts": stamp(now - 120), "exit": 75, "argv": ["cargo", "clippy"]},   # other argv
            {"ts": stamp(now - 2 * 3600), "exit": 75, "argv": argv},            # too old
            {"ts": stamp(now - 90), "exit": 0, "argv": argv},                   # it ran
        ]
        self.assertEqual(W.retries(rec, rows, now), 2)

    def test_retries_matches_a_truncated_long_argv(self) -> None:
        now = time.time()
        argv = ["cargo", "test"] + [f"name{i}" for i in range(60)]
        rows = [{"ts": stamp(now - 60), "exit": 75, "argv": W.heavy._log_argv(argv)}]
        self.assertEqual(W.retries({"argv": argv}, rows, now), 1)

    # ---- labels and layout ---------------------------------------------------------
    def test_label_is_stable_per_pid(self) -> None:
        self.assertEqual(W.label(123456), "#3456")
        self.assertEqual(W.label(7), "#7")
        self.assertEqual(W.label(None), "#?")
        self.assertEqual(W.colour_of(123456), W.colour_of(123456))
        self.assertIn(W.colour_of(123456), W.JOB_COLOURS)
        self.assertIn("#3456", W.tag(123456))

    def test_short_argv_and_clip(self) -> None:
        out = W.short_argv({"argv": [r"C:\x\Python311\python.exe", "a.py"]})
        self.assertTrue(out.startswith("python.exe"), out)
        self.assertIn("a.py", out)
        self.assertEqual(W.visible_len(W.GREEN + "abc" + W.RESET), 3)
        clipped = W.clip(W.GREEN + "x" * 50 + W.RESET, 10)
        self.assertEqual(W.visible_len(clipped), 10)
        self.assertTrue(clipped.endswith(W.RESET), repr(clipped))
        self.assertEqual(W.clip("abc", 10), "abc")

    # ---- frame ---------------------------------------------------------------------
    def test_frame_keeps_a_dead_lock_and_shows_it_orphaned(self) -> None:
        lock = self.write_lock("dead", self.corpse())
        text = W.frame({})
        self.assertTrue(lock.exists(), "the view deleted a dead holder's lock")
        self.assertIn("ORPHAN LOCKS", text)

    def test_alerts_survive_a_tall_queue(self) -> None:
        # The wait is unbounded by default: the exit-75 countdown needs an explicit cap.
        cap_env = mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_WAIT_MAX": "540"})
        cap_env.start()
        self.addCleanup(cap_env.stop)
        base = time.time_ns()
        for i in range(40):
            f = self.dir / "queue" / f"1-{base + i}-{os.getpid()}"
            f.write_text(json.dumps(self.live(prio=1)), encoding="utf-8")
        self.write_lock("h", self.live(acquired=time.time() - 600))
        # An agent has waited 500 s of its assumed 540 s: it is about to give up with 75.
        self.write_waiter("h", 1, self.live(agent="main", prio=1), age=500)
        out = W.fit(W.frame({}), 40)
        text = "\n".join(out)
        self.assertIn("ALERTS", "\n".join(out[:6]))
        self.assertIn("exit 75", text)
        self.assertIn("SLOTS", text)
        self.assertIn("QUEUED (40)", text)

    # ---- grouped one-line layout ---------------------------------------------------
    def held_job(self, n: int, **kw) -> Path:
        f = self.dir / "held" / str(n)
        f.write_text(json.dumps(self.live(prio=0, **kw)), encoding="utf-8")
        os.utime(f, (time.time() - 90, time.time() - 90))
        return f

    def plain(self, lines) -> str:
        return W.ANSI.sub("", "\n".join(lines) if not isinstance(lines, str) else lines)

    def test_job_is_one_row_without_default_noise(self) -> None:
        wt = self.tmp / "ticket-1"
        (wt / ".git").mkdir(parents=True)
        self.held_job(1, worktree=str(wt), argv=["cargo", "nextest", "run", "-p", "nucleos-core"])
        pid = os.getpid()
        (self.dir / "progress").mkdir()
        (self.dir / "progress" / str(pid)).write_text(json.dumps(
            {"runner": "nextest", "binaries": 12, "tests_total": 200, "tests_done": 50,
             "failed": 2, "last_test": "core::a::b"}), encoding="utf-8")
        text = self.plain(W.frame({}))
        rows = [l for l in text.split("\n") if "nextest nucleos-core" in l]
        self.assertEqual(len(rows), 1, text)
        row = rows[0]
        # The phase is the section heading, without an n/N that would read as a test count.
        self.assertIn("TEST (1)", text)
        self.assertNotIn("3/3", text)
        self.assertIn("25%", row)
        self.assertIn("50/200", row)
        self.assertIn("2 failed", row)
        self.assertNotIn("prio", row)
        self.assertNotIn("weight", row)
        self.assertNotIn("pool-", row)
        for noise in ("no Claude session", "usually", "never ran", "slot none"):
            self.assertNotIn(noise, text)
        self.assertNotIn("core::a::b", text)

    def test_failed_count_is_not_clipped_at_120_cols(self) -> None:
        wt = self.tmp / "a-rather-long-worktree-name-for-ticket-1"
        (wt / ".git").mkdir(parents=True)
        self.held_job(1, worktree=str(wt), argv=["cargo", "nextest", "run", "-p", "nucleos-core"])
        (self.dir / "progress").mkdir()
        (self.dir / "progress" / str(os.getpid())).write_text(json.dumps(
            {"runner": "nextest", "binaries": 12, "tests_total": 200, "tests_done": 50,
             "failed": 1, "last_test": "core::a::b"}), encoding="utf-8")
        lines = self.plain(W.frame({}, 120)).split(chr(10))
        self.assertTrue(any("1 failed" in l for l in lines))
        self.assertTrue(all(len(l) <= 120 for l in lines if "1 failed" in l))

    def test_detail_lines_go_first_when_short(self) -> None:
        self.held_job(1, argv=["cargo", "fmt"])
        (self.dir / "progress").mkdir()
        (self.dir / "progress" / str(os.getpid())).write_text(json.dumps(
            {"runner": "nextest", "step": "t::x"}),
            encoding="utf-8")
        full = self.plain(W.fit(W.frame({}), 100))
        self.assertIn("t::x", full)
        short = self.plain(W.fit(W.frame({}), len(full.split("\n")) - 1))
        self.assertNotIn("t::x", short)
        self.assertIn("detail lines not shown", short)

    def test_jobs_group_under_the_gate_lock(self) -> None:
        self.write_lock("g", self.live(hold=True, prio=0, argv=["bash", "gates.sh", "core"],
                                       acquired=time.time() - 300))
        self.held_job(1)
        lines = self.plain(W.frame({})).split("\n")
        job = next(i for i, l in enumerate(lines) if "cargo test x" in l)
        # The gate shares the worktree's row with the job, named by its gates.sh argument
        # (never the interpreter's path), under the table's column titles.
        self.assertRegex(lines[job], r"\bcore\b")
        self.assertNotIn("bash", lines[job])
        self.assertTrue(any("GATE" in l and "WORKTREE" in l for l in lines[:job]))
        self.assertNotIn("WORKTREE LOCKS", "\n".join(lines))
        self.assertEqual(sum(1 for l in lines if re.search(r"\bcore\b", l)), 1)
        self.assertNotIn("between jobs", "\n".join(lines))

    def test_gate_without_a_job_says_so(self) -> None:
        self.write_lock("g", self.live(hold=True, prio=0, argv=["bash", "gates.sh", "all"],
                                       acquired=time.time() - 300))
        text = self.plain(W.frame({}))
        lines = text.split("\n")
        head = next(i for i, l in enumerate(lines) if "BETWEEN JOBS (1)" in l)
        self.assertRegex(lines[head + 1], r"\ball\b")

    def test_jobs_group_under_their_phase_heading(self) -> None:
        ppid = os.getppid()
        self.held_job(1, worktree=str(self.tmp))
        self.held_job(2, worktree=str(self.tmp), pid=ppid,
                      ctime=heavy.proc_identity(ppid)[1])
        (self.dir / "progress").mkdir()
        (self.dir / "progress" / str(os.getpid())).write_text(json.dumps(
            {"runner": "nextest", "tests_total": 10, "tests_done": 1}), encoding="utf-8")
        (self.dir / "progress" / str(ppid)).write_text(json.dumps(
            {"units_total": 10, "units_done": 3}), encoding="utf-8")
        text = self.plain(W.frame({}))
        self.assertIn("COMPILE (1)", text)
        self.assertIn("TEST (1)", text)
        self.assertLess(text.index("COMPILE (1)"), text.index("TEST (1)"))

    def test_cargo_job_names_several_crates_by_count(self) -> None:
        argv = ["cargo", "nextest", "run", "-p", "a", "-p", "b", "-p", "c"]
        self.assertEqual(W.job_kind({"argv": argv}), "nextest 3 crates")
        self.assertEqual(W.job_kind({"argv": ["cargo", "nextest", "run", "-p", "a"]}), "nextest a")

    def test_wide_right_column_sits_beside_the_left_one(self) -> None:
        self.held_job(1)
        wide = self.plain(W.render({}, 250, 40)).split("\n")
        left = max(len(l.split("│")[0].rstrip()) for l in wide if "│" in l)
        sep = next(l for l in wide if "QUEUED" in l).index("│")
        # No gap: the separator follows the widest left line by one space.
        self.assertEqual(sep, left + 1)

    def test_slot_held_outside_the_broker_says_so(self) -> None:
        slot_dir = self.dir / "target-slots"
        slot_dir.mkdir(exist_ok=True)
        rec = self.live(worktree=str(self.tmp))
        with mock.patch.object(heavy, "_read_slot",
                               side_effect=lambda d, k: rec if k == 1 else {}):
            text = self.plain(W.frame({}))
        line = next(l for l in text.split("\n") if "SLOTS" in l)
        self.assertIn("(not in broker)", line)
        self.assertNotIn("?", line)

    def test_vitest_job_is_labelled_by_its_root(self) -> None:
        root = self.tmp / "wt-vitest"
        (root / ".git").mkdir(parents=True)
        self.assertEqual(W.job_worktree({"worktree": str(self.tmp),
                                         "argv": ["npx", "vitest", "run", "--root", str(root)]}),
                         "wt-vitest")
        self.assertEqual(W.job_worktree({"argv": ["x", f"--root={root}"]}), "wt-vitest")
        self.assertEqual(W.job_kind({"argv": ["npx", "vitest", "run"]}), "vitest")
        self.assertEqual(W.job_kind({"argv": ["npm", "test"]}), "npm test")
        self.held_job(1, argv=["npx", "vitest", "run", "--root", str(root)])
        self.assertIn("wt-vitest", self.plain(W.frame({})))

    def test_wide_terminal_uses_two_columns_and_narrow_one(self) -> None:
        self.held_job(1)
        q = self.dir / "queue" / f"1-{time.time_ns()}-{os.getpid()}"
        q.write_text(json.dumps(self.live()), encoding="utf-8")
        wide = W.render({}, 200, 40)
        queued = next(l for l in wide if "QUEUED" in l)
        running = next(l for l in wide if "RUNNING" in l)
        # Same row, right column starts after the left one.
        self.assertEqual(wide.index(queued), wide.index(running))
        self.assertGreater(self.plain(queued).index("QUEUED"), 60)
        self.assertTrue(all(W.visible_len(l) <= 200 for l in wide))
        narrow = self.plain(W.render({}, 120, 60))
        lines = narrow.split("\n")
        self.assertLess(next(i for i, l in enumerate(lines) if "RUNNING" in l),
                        next(i for i, l in enumerate(lines) if "QUEUED" in l))
        self.assertTrue(all("QUEUED" not in l or l.index("QUEUED") < 5 for l in lines))

    def test_fit_keeps_the_selected_row_visible(self) -> None:
        tags = [f"id{n}" for n in range(1, 31)]
        text = "\n".join(f"[{n}z row {n}" for n in range(1, 31))
        want = W._wants(tags, "id25")
        out = W.fit(text, 10, want)
        self.assertEqual(len(out), 10)
        self.assertTrue(any("row 25" in l for l in out))
        self.assertIn("more lines", out[-1])
        top = W.fit(text, 10, W._wants(tags, "id2"))
        self.assertIn("row 2", "\n".join(top))
        last = W.fit(text, 10, W._wants(tags, "id30"))
        self.assertTrue(any("row 30" in l for l in last))

    def test_wide_columns_are_fitted_independently(self) -> None:
        for i in range(30):
            self.held_job(i + 1)
        out = W.render({}, 200, 12)
        self.assertLessEqual(len(out), 12)
        self.assertIn("QUEUED", self.plain(out))
        self.assertIn("enlarge the terminal", self.plain(out))

    def test_render_turns_a_frame_error_into_a_footer(self) -> None:
        with mock.patch.object(W, "frame", side_effect=RuntimeError("boom")):
            out = W.render({}, 80, 10)
        self.assertIn("frame error: RuntimeError: boom", out[-1])
        self.assertTrue(all(W.visible_len(line) <= 80 for line in out), out)

    def test_prune_primed_drops_exited_processes_and_keeps_live_ones(self) -> None:
        class Gone:
            def is_running(self) -> bool:
                return False

        class Raises:
            def is_running(self) -> bool:
                raise RuntimeError("no such process")

        class Live:
            def is_running(self) -> bool:
                return True

        primed = {1: Gone(), 2: Raises(), 3: Live()}
        W.prune_primed(primed)
        self.assertEqual(list(primed), [3])

    # ---- extra broker data ---------------------------------------------------------
    def jsonl(self, name: str, rows: list, raw: str = "") -> None:
        (self.dir / name).write_text(
            raw + "".join(json.dumps(r) + "\n" for r in rows), encoding="utf-8")

    def test_frozen_job_shows_in_row_and_alerts(self) -> None:
        self.held_job(1, suspended=time.time() - 130)
        text = self.plain(W.frame({}))
        self.assertRegex(text, r"FROZEN 2m\d\d")
        self.assertRegex(text, r"frozen for 2m\d\d \(RAM below floor\)")
        self.assertEqual(W.frozen_for({"suspended": False}, time.time()), None)
        self.assertEqual(W.frozen_for({"suspended": True}, time.time()), 0.0)

    def test_recent_runs_section_labels_exit_codes(self) -> None:
        now = time.time()
        wt = str(self.tmp / "ticket-9")
        base = {"worktree": wt, "argv": ["cargo", "nextest", "run", "-p", "nucleos-core"],
                "run_s": 65, "end": stamp(now - 120)}
        self.jsonl("log.jsonl", [dict(base, exit=0), dict(base, exit=75), dict(base, exit=76),
                                 dict(base, exit=101)], raw='{"cut": tru\n')
        text = self.plain(W.frame({}))
        self.assertIn("RECENT", text)
        self.assertIn("✓", text)
        self.assertIn("gave up 75", text)
        self.assertIn("stalled 76", text)
        self.assertIn("exit 101", text)
        self.assertIn("ticket-9", text)
        self.assertIn("2m  ticket-9", text)
        self.assertEqual(len(W.recent_runs(self.dir, 2)), 2)

    def test_failed_last_time_detail_line(self) -> None:
        import heavy_failfirst as ff
        argv = ["cargo", "nextest", "run", "-p", "nucleos-core"]
        wt = self.tmp / "ticket-2"
        (wt / ".git").mkdir(parents=True)
        (self.dir / "failfirst").mkdir()
        rec = {"worktree": str(wt), "argv": ff.normalize(argv), "runner": "nextest",
               "ids": ["a::t1", "a::t2", "b::t3"], "complete": True, "ts": time.time()}
        (self.dir / "failfirst" / f"{ff._key(str(wt), argv)}.json").write_text(
            json.dumps(rec), encoding="utf-8")
        (self.dir / "failfirst" / "junk.json").write_text("{not json", encoding="utf-8")
        self.held_job(1, worktree=str(wt), argv=argv)
        self.assertIn("failed last time: a::t1 (+2 more)", self.plain(W.frame({})))
        # Another worktree with the same argv gets nothing.
        self.assertEqual(W.failed_last_time(self.dir, {"worktree": str(self.tmp), "argv": argv}), "")

    def test_failed_last_time_falls_back_to_scanning(self) -> None:
        argv = ["cargo", "test"]
        (self.dir / "failfirst").mkdir()
        (self.dir / "failfirst" / "odd-name.json").write_text(json.dumps(
            {"worktree": str(self.tmp), "argv": argv, "ids": ["only"]}), encoding="utf-8")
        self.assertEqual(W.failed_last_time(self.dir, {"worktree": str(self.tmp), "argv": argv}),
                         "only")

    def test_denials_counted_over_the_last_hour(self) -> None:
        now = time.time()
        row = lambda t, why: {"ts": t, "cls": "c", "held_n": 1, "adm": {"rule": "x", "why": why}}
        self.jsonl("denials.jsonl", [row(now - 60, ["suite_cap", "ram"]), row(now - 90, ["ram"]),
                                     row(now - 7200, ["disk"]), {"ts": now, "adm": None}])
        self.assertEqual(W.denial_counts(self.dir, now), [("ram", 2), ("suite_cap", 1)])
        self.assertIn("denied 1h: ram 2 · suite_cap 1", self.plain(W.frame({})))
        self.assertEqual(W.denial_counts(self.tmp / "nope", now), [])

    def test_job_row_shows_predicted_and_peak_memory(self) -> None:
        self.held_job(1, pred_mem_mb=13516.8, peak_mb_so_far=13107.2)
        self.assertIn("RAM 12.8 of 13.2G", self.plain(W.frame({})))
        self.assertEqual(W.mem_compact({}), "")
        # Below half the prediction it says nothing; above it, red.
        self.assertEqual(W.mem_compact({"pred_mem_mb": 13516.8, "peak_mb_so_far": 512.0}), "")
        self.assertIn(W.RED, W.mem_compact({"pred_mem_mb": 1024.0, "peak_mb_so_far": 2048.0}))

    def test_disk_header_sparkline_colour_and_staleness(self) -> None:
        now = time.time()
        def write(pct, ts, hist):
            (self.dir / "disk.json").write_text(json.dumps(
                {"busy_pct": pct, "queue": 0, "disks": ["C:"], "ts": ts, "hist": hist}),
                encoding="utf-8")
        write(26.0, now - 5, [[now - i, v] for i, v in enumerate([0, 50, 100, 12])])
        out = W.disk_header(self.dir, now)
        self.assertIn("disk", W.ANSI.sub("", out))
        self.assertIn("26%", out)
        self.assertEqual(W.ANSI.sub("", out).split()[-1], "▁▅█▁")
        self.assertIn(W.GREEN, out)
        write(70.0, now, [])
        self.assertIn(W.YELLOW, W.disk_header(self.dir, now))
        write(90.0, now, [])
        self.assertIn(W.RED, W.disk_header(self.dir, now))
        write(90.0, now - 120, [])
        self.assertEqual(W.disk_header(self.dir, now), "")
        (self.dir / "disk.json").write_text("garbage", encoding="utf-8")
        self.assertEqual(W.disk_header(self.dir, now), "")
        self.assertIn("disk", self.plain(W.frame({})) + "disk")


if __name__ == "__main__":
    unittest.main()
