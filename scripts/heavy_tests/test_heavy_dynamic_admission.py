#!/usr/bin/env python3
"""RED tests for the heavy broker's `dynamic` admission (the default mode): the head of the
queue is admitted while fewer than capacity() jobs are held AND (nothing is held, or the live
probe shows room: free RAM, idle cores, and a settle window since the last admission). An
unreadable probe falls back to the static weight sum.

Black-box: `scripts/heavy.py` runs as a subprocess against a throwaway NUCLEOS_HEAVY_DIR with
NO NUCLEOS_HEAVY_CAPACITY (that switch forces static mode); the live probe is injected with
NUCLEOS_HEAVY_FAKE_PROBE. The "heavy commands" are a fake `cargo` (weight 2 for `test`, 1 for
`check`) that runs a sleeper waiting on a stop file; nothing real is compiled. The pure
`dynamic_fit` is tested by importing scripts/heavy_cost.py.

    python -m pytest -q scripts/heavy_tests/test_heavy_dynamic_admission.py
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
HEAVY = ROOT / "scripts" / "heavy.py"
COST = ROOT / "scripts" / "heavy_cost.py"

SLEEPER = r'''
import os, pathlib, sys, time

d = pathlib.Path(os.environ["SLEEPER_DIR"])
tag = sys.argv[-1]
# heavy.py's own `cargo metadata` / `cargo clean` (slot handoff) must return at once.
if "metadata" in sys.argv[1:] or "clean" in sys.argv[1:]:
    sys.exit(0)
(d / f"{tag}.start").write_text(str(os.getpid()))
while d.is_dir() and not ((d / f"{tag}.stop").exists() or (d / "all.stop").exists()):
    time.sleep(0.05)
'''

ADM_KEYS = {"mode", "rule", "avail_mb", "idle_cores", "held_n", "busy_cores", "held_pred", "why",
            "held_pending", "reserved_mb", "idle_eff"}


def wait_for(pred, timeout: float = 30.0, step: float = 0.1) -> bool:
    deadline = time.time() + timeout
    while time.time() < deadline:
        if pred():
            return True
        time.sleep(step)
    return pred()


def probe_json(avail_mb: float = 20000, busy: float | None = 2) -> str:
    return json.dumps({"logical": 12, "total_mb": 32000, "avail_mb": avail_mb,
                       "busy_cores": busy})


def read_jsonl(path: Path) -> list[dict]:
    if not path.exists():
        return []
    return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines()
            if line.strip()]


class Broker(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="heavy-dyn-"))
        self.state = self.tmp / "state"
        self.d = self.tmp / "marks"
        self.d.mkdir()
        self.procs: list[subprocess.Popen] = []
        self.holders: list[subprocess.Popen] = []
        (self.tmp / "sleeper.py").write_text(SLEEPER, encoding="utf-8")
        if os.name == "nt":
            self.cargo = self.tmp / "cargo.cmd"
            self.cargo.write_text(
                f'@echo off\r\n"{sys.executable}" "{self.tmp / "sleeper.py"}" %*\r\n'
                "exit /b %ERRORLEVEL%\r\n",
                encoding="utf-8",
            )
        else:
            self.cargo = self.tmp / "cargo"
            self.cargo.write_text(
                f'#!/bin/sh\nexec "{sys.executable}" "{self.tmp / "sleeper.py"}" "$@"\n',
                encoding="utf-8",
            )
            self.cargo.chmod(0o755)
        self.addCleanup(self._teardown)

    def _teardown(self) -> None:
        (self.d / "all.stop").write_text("x")
        for h in self.holders:
            h.kill()
            h.wait()
        for p in self.procs:
            try:
                p.wait(timeout=15)
            except Exception:
                p.kill()
        shutil.rmtree(self.tmp, True)

    # ---- helpers -------------------------------------------------------------------
    def env(self, probe: str | None = None, settle: str = "0.3", **extra: str) -> dict:
        env = dict(os.environ)
        for k in list(env):
            if k.startswith("NUCLEOS_HEAVY"):
                env.pop(k)
        env.update(
            NUCLEOS_HEAVY_DIR=str(self.state),
            NUCLEOS_HEAVY_POLL_S="0.1",
            NUCLEOS_HEAVY_FAILFIRST="0",  # these fakes read argv; failfirst appends a flag
            # No pooled target dirs: their 3 slots per worktree would cap these tests at 3
            # jobs before the admission rule under test does.
            NUCLEOS_HEAVY_TARGET="0",
            NUCLEOS_HEAVY_SETTLE_S=settle,
            NUCLEOS_HEAVY_FAKE_PROBE=probe if probe is not None else probe_json(),
            SLEEPER_DIR=str(self.d),
        )
        env.update(extra)
        return env

    def broker(self, tag: str, sub: str = "test", wait_max: str | None = None,
               **env_kw) -> subprocess.Popen:
        args = [sys.executable, str(HEAVY)]
        if wait_max is not None:
            args += ["--wait-max", wait_max]
        args += ["--", str(self.cargo), sub, tag]
        p = subprocess.Popen(args, env=self.env(**env_kw), cwd=str(ROOT),
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.procs.append(p)
        return p

    def started(self, tag: str) -> bool:
        return (self.d / f"{tag}.start").exists()

    def stop(self, tag: str) -> None:
        (self.d / f"{tag}.stop").write_text("x")

    def held_files(self) -> list[Path]:
        h = self.state / "held"
        return sorted(h.iterdir()) if h.exists() else []

    def assert_started(self, tag: str) -> None:
        self.assertTrue(wait_for(lambda: self.started(tag)), f"{tag} never started")

    def assert_stays_queued(self, tag: str, secs: float = 1.2) -> None:
        time.sleep(secs)
        self.assertFalse(self.started(tag), f"{tag} was admitted without room")

    def finish(self, p: subprocess.Popen) -> None:
        out, err = p.communicate(timeout=30)
        self.assertEqual(p.returncode, 0, out + err)

    def hold_foreign(self, weight: int) -> None:
        """A held record owned by a live process outside the broker (its weight is the only
        thing the static fallback can see)."""
        holder = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(120)"])
        self.holders.append(holder)
        held = self.state / "held"
        held.mkdir(parents=True, exist_ok=True)
        (held / str(holder.pid)).write_text(
            json.dumps({"pid": holder.pid, "weight": weight}), encoding="utf-8")

    # ---- acceptance ----------------------------------------------------------------
    # 1
    def test_idle_machine_admits_three_weight_2_jobs(self) -> None:
        # Static would stop at two (2 + 2 = 4 of 4); an idle machine takes a third.
        ps = [self.broker(t, "test") for t in ("a", "b", "c")]
        for t in ("a", "b", "c"):
            self.assert_started(t)
        self.assertEqual(len(self.held_files()), 3)
        for t in ("a", "b", "c"):
            self.stop(t)
        for p in ps:
            self.finish(p)

    # 2
    def test_low_avail_second_job_waits_until_release(self) -> None:
        low = probe_json(avail_mb=500)  # below the 1536 MB default floor
        a = self.broker("a", "check", probe=low)
        self.assert_started("a")
        b = self.broker("b", "check", probe=low)
        self.assert_stays_queued("b")
        self.stop("a")
        self.finish(a)
        # Alone again: admitted whatever the probe says.
        self.assert_started("b")
        self.stop("b")
        self.finish(b)

    # 3
    def test_settle_window_delays_second_admission(self) -> None:
        # A broker's own start-up takes up to ~1 s under load, so the window must be wide
        # enough that "b is still waiting at 2 s" cannot be explained by start-up alone.
        # 6 GB of 32 free is above the floor but short of the settle waiver's 25%.
        tight = probe_json(avail_mb=6000)
        # The default floor on this probe (32000 MB total) is 8000 MB, so pin the old one.
        floor = {"NUCLEOS_HEAVY_MIN_AVAIL_MB": "1536"}
        a = self.broker("a", "check", probe=tight, settle="4", **floor)
        self.assert_started("a")
        t_a = time.time()
        b = self.broker("b", "check", probe=tight, settle="4", **floor)
        time.sleep(2.0)
        self.assertFalse(self.started("b"), "b admitted inside the settle window")
        self.assert_started("b")
        # Generous bound: a's admission preceded its marker by a moment, so the window is
        # measured from just before t_a.
        self.assertGreaterEqual(time.time() - t_a, 3.0)
        self.stop("a")
        self.stop("b")
        self.finish(a)
        self.finish(b)

    # 4
    def test_never_more_than_capacity_held(self) -> None:
        tags = ["a", "b", "c", "d", "e"]
        # The dynamic job ceiling defaults to 8; pin it to 4 so the fifth job must wait.
        ps = [self.broker(t, "check", NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS="4") for t in tags]
        # The five brokers race to the queue, so which one waits is not known in advance.
        def running() -> list[str]:
            return [t for t in tags if self.started(t)]
        self.assertTrue(wait_for(lambda: len(running()) >= 4), f"only {running()} started")
        time.sleep(1.2)
        self.assertEqual(len(running()), 4, "a fifth job was admitted past the ceiling")
        self.assertLessEqual(len(self.held_files()), 4)
        (waiting,) = [t for t in tags if not self.started(t)]
        self.stop(running()[0])
        self.assert_started(waiting)
        for t in tags:
            self.stop(t)
        for p in ps:
            self.finish(p)

    # 5
    def test_unreadable_probe_falls_back_to_static_sum(self) -> None:
        broken = "not json{"
        # Weight 4 held fills the static budget: a weight-1 job waits.
        self.hold_foreign(4)
        b = self.broker("b", "check", probe=broken)
        self.assert_stays_queued("b")
        for h in self.holders:
            h.kill()
            h.wait()
        self.holders.clear()
        for f in self.held_files():
            f.unlink()
        self.assert_started("b")
        self.stop("b")
        self.finish(b)
        # Weight 2 held leaves room for a weight-2 job (2 + 2 <= 4), settle window or not.
        self.hold_foreign(2)
        c = self.broker("c", "test", probe=broken, settle="60")
        self.assert_started("c")
        self.stop("c")
        self.finish(c)

    # 6
    def test_static_mode_keeps_weight_sum(self) -> None:
        extra = {"NUCLEOS_HEAVY_ADMISSION": "static"}
        a = self.broker("a", "test", **extra)
        b = self.broker("b", "test", **extra)
        self.assert_started("a")
        self.assert_started("b")
        c = self.broker("c", "test", **extra)
        self.assert_stays_queued("c")
        self.stop("a")
        self.assert_started("c")
        for t in ("a", "b", "c"):
            self.stop(t)
        for p in (a, b, c):
            self.finish(p)

    # 7
    def test_adm_recorded_in_held_record_and_log_row(self) -> None:
        a = self.broker("a", "check")
        self.assert_started("a")
        b = self.broker("b", "check")
        self.assert_started("b")
        recs = [json.loads(f.read_text(encoding="utf-8")) for f in self.held_files()]
        adms = [r.get("adm") for r in recs]
        for adm in adms:
            self.assertIsInstance(adm, dict, recs)
            self.assertEqual(set(adm), ADM_KEYS)
            self.assertEqual(adm["mode"], "dynamic")
        self.assertEqual(sorted(a_["rule"] for a_ in adms), ["alone", "room"])
        alone = next(a_ for a_ in adms if a_["rule"] == "alone")
        room = next(a_ for a_ in adms if a_["rule"] == "room")
        self.assertEqual(alone["held_n"], 0)
        self.assertEqual(room["held_n"], 1)
        self.assertEqual(room["avail_mb"], 20000)
        # 12 logical - 2 busy - the first job's pending cores (summed, not max-ed).
        self.assertAlmostEqual(room["idle_cores"], 10.0 - room["held_pending"], delta=0.11)
        self.stop("a")
        self.stop("b")
        self.finish(a)
        self.finish(b)
        rows = [r for r in read_jsonl(self.state / "log.jsonl") if r.get("adm")]
        self.assertEqual(len(rows), 2, rows)
        for r in rows:
            self.assertEqual(set(r["adm"]), ADM_KEYS)
            self.assertIn(r["adm"]["rule"], ("alone", "room", "static_fallback"))
        self.assertEqual(sorted(r["adm"]["rule"] for r in rows), ["alone", "room"])


class Pure(unittest.TestCase):
    def load(self):
        keys = ("NUCLEOS_HEAVY_CAPACITY", "NUCLEOS_HEAVY_ADMISSION",
                "NUCLEOS_HEAVY_MIN_AVAIL_MB", "NUCLEOS_HEAVY_MIN_IDLE_CORES",
                "NUCLEOS_HEAVY_SETTLE_S", "NUCLEOS_HEAVY_FAKE_PROBE",
                "NUCLEOS_HEAVY_SETTLE_FREE_PCT", "NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS")
        patcher = mock.patch.dict(os.environ, {}, clear=False)
        patcher.start()
        self.addCleanup(patcher.stop)
        for k in keys:
            os.environ.pop(k, None)
        # An empty state dir: the host's real config.json (max_jobs) must not leak in.
        empty = tempfile.mkdtemp(prefix="heavy-dyn-cfg-")
        self.addCleanup(shutil.rmtree, empty, True)
        os.environ["NUCLEOS_HEAVY_DIR"] = empty
        spec = importlib.util.spec_from_file_location("heavy_cost_dyn_under_test", COST)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        return mod

    @staticmethod
    def probe(busy, avail=20000):
        return {"logical": 12, "total_mb": 32000, "avail_mb": avail, "busy_cores": busy}

    def test_dynamic_fit_reserves_unused_predicted_share_of_held(self) -> None:
        c = self.load()
        # 3 held compiles predicted at 17.5 cores each, machine still mostly idle (busy 2 of 12):
        # the not-yet-used share (52.5 - 2) must be subtracted, so a 4th is not admitted.
        ok, adm = c.dynamic_fit(3, self.probe(2), 100.0, 8, True, held_pred_cores=52.5)
        self.assertFalse(ok)
        self.assertEqual(adm["rule"], "room")
        self.assertEqual(adm["idle_cores"], -42.5)
        # Without the held prediction the old behaviour (the bug) admitted it.
        ok, _ = c.dynamic_fit(3, self.probe(2), 100.0, 8, True)
        self.assertTrue(ok)
        # Busy and pending are summed, not max()-ed: 12 - 6 - 4 = 2 idle.
        ok, adm = c.dynamic_fit(1, self.probe(6), 100.0, 8, True, held_pred_cores=4.0)
        self.assertTrue(ok)
        self.assertEqual(adm["idle_cores"], 2.0)
        # A small prediction leaves room: 12 - 2 - 5 = 5 idle.
        ok, adm = c.dynamic_fit(1, self.probe(2), 100.0, 8, True, held_pred_cores=5.0)
        self.assertTrue(ok)
        self.assertEqual(adm["idle_cores"], 5.0)

    def test_held_pred_decays_with_age(self) -> None:
        c = self.load()
        now = 1_000_000.0
        self.assertEqual(c.held_pred_cores([{"weight": 2, "pred_cores": 10, "admitted_at": now}],
                                           now=now), 5.0)
        self.assertEqual(c.held_pred_cores([{"weight": 2, "pred_cores": 10,
                                             "admitted_at": now - 60}], now=now), 2.5)
        for age in (120, 500):
            self.assertEqual(c.held_pred_cores([{"weight": 2, "pred_cores": 10,
                                                 "admitted_at": now - age}], now=now), 0)
        # No admitted_at: the lock file's mtime stands in for the admission time.
        tmp = Path(tempfile.mkdtemp(prefix="heavy-pred-"))
        self.addCleanup(shutil.rmtree, tmp, True)
        f = tmp / "slot.lock"
        f.write_text("x")
        os.utime(f, (now - 60, now - 60))
        rec = {"weight": 2, "pred_cores": 10}
        self.assertEqual(c.held_pred_cores([(f, rec)], now=now), 2.5)

    def test_held_pred_future_admitted_at_is_clamped(self) -> None:
        c = self.load()
        now = 1_000_000.0
        # A clock stepped back: admitted_at in the future never reserves more than FACTOR*pred.
        self.assertEqual(c.held_pred_cores([{"weight": 2, "pred_cores": 10,
                                             "admitted_at": now + 60}], now=now), 5.0)

    def test_held_pred_counts_every_weight(self) -> None:
        c = self.load()
        now = 1_000_000.0
        w1 = {"weight": 1, "pred_cores": 10, "admitted_at": now}
        w2 = {"weight": 2, "pred_cores": 10, "admitted_at": now}
        self.assertEqual(c.held_pred_cores([w1], now=now), 5.0)
        self.assertEqual(c.held_pred_cores([w1, w2, w2], now=now), 15.0)

    def test_effective_idle_matches_watch_view(self) -> None:
        c = self.load()
        self.assertEqual(c.effective_idle(12, 2, 5.0), 5.0)
        self.assertEqual(c.effective_idle(12, 8, 5.0), -1.0)
        self.assertEqual(c.effective_idle(12, 2, 52.5), -42.5)
        self.assertIsNone(c.effective_idle(12, None, 5.0))
        # The watch must show the same idle the broker decides on.
        sys.path.insert(0, str(ROOT / "scripts"))
        self.addCleanup(sys.path.remove, str(ROOT / "scripts"))
        spec = importlib.util.spec_from_file_location("heavy_watch_dyn_under_test",
                                                      ROOT / "scripts" / "heavy_watch.py")
        watch = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(watch)
        tmp = Path(tempfile.mkdtemp(prefix="heavy-watch-"))
        self.addCleanup(shutil.rmtree, tmp, True)
        f = tmp / "slot.lock"
        f.write_text("x")
        rec = {"weight": 2, "pred_cores": 10, "admitted_at": time.time()}
        held = [(f, rec)]
        with mock.patch.object(watch.heavy, "_cost_mod", return_value=c), \
                mock.patch.object(c, "admission_mode", return_value="dynamic"), \
                mock.patch.object(c, "dynamic_probe", return_value=self.probe(2)):
            st = watch.dynamic_state(held)
        # The reserve decays with wall-clock time between the two reads, so allow drift.
        self.assertAlmostEqual(st["idle"], c.effective_idle(12, 2, c.held_pred_cores(held)),
                               delta=0.05)

    def test_reservation_blocks_unramped_burst(self) -> None:
        """2026-11-29: 7 held jobs that have not ramped up and a 9.8 GB head, 37 GB available."""
        c = self.load()
        os.environ["NUCLEOS_HEAVY_SETTLE_S"] = "0"
        now = time.time()
        held = [{"weight": 2, "pred_cores": 3.0, "pred_mem_mb": 9000, "admitted_at": now}
                for _ in range(7)]
        probe = {"logical": 32, "total_mb": 65000, "avail_mb": 37288, "busy_cores": 2}
        reserved = c.held_reserved_mb(held)
        self.assertEqual(reserved, 7 * 9000)
        ok, adm = c.dynamic_fit(7, probe, 100.0, 12, True, held_pred_cores=c.held_pred_cores(held),
                                reserved_mb=reserved, head_pred_mem_mb=9822, head_pred_cores=8.0)
        self.assertFalse(ok)
        self.assertIn("ram", adm["why"])
        self.assertEqual(adm["reserved_mb"], 63000)
        self.assertEqual(adm["held_pending"], 10.5)  # factor 0.5 * 7 * 3.0
        self.assertEqual(adm["idle_eff"], 19.5)
        # Cores are fine (19.5 idle), so only RAM blocks.
        self.assertNotIn("idle", adm["why"])
        # A job past its peak releases its reservation.
        for r in held:
            r["peak_mb_so_far"] = 9000
        self.assertEqual(c.held_reserved_mb(held), 0.0)
        ok, adm = c.dynamic_fit(7, probe, 100.0, 12, True, held_pred_cores=0.0,
                                reserved_mb=c.held_reserved_mb(held), head_pred_mem_mb=9822,
                                head_pred_cores=8.0)
        self.assertTrue(ok, adm)
        # A peak above the prediction never reserves a negative amount.
        self.assertEqual(c.held_reserved_mb([{"pred_mem_mb": 100, "peak_mb_so_far": 500}]), 0.0)
        # A missing field counts as 0 observed.
        self.assertEqual(c.held_reserved_mb([{"weight": 2, "pred_mem_mb": 100}]), 100.0)

    def test_head_cores_need_only_min_idle(self) -> None:
        c = self.load()
        # head_pred_cores is accepted but no longer raises the idle requirement (MIN_IDLE = 1).
        ok, _ = c.dynamic_fit(1, self.probe(10), 100.0, 8, True, head_pred_cores=16.0)
        self.assertTrue(ok)  # 2 idle >= 1
        ok, adm = c.dynamic_fit(1, self.probe(12), 100.0, 8, True, head_pred_cores=16.0)
        self.assertFalse(ok)  # 0 idle < 1
        self.assertEqual(adm["why"], ["idle"])

    def test_reservation_only_in_compile_phase_and_window(self) -> None:
        c = self.load()
        now = 1_000_000.0
        rec = {"weight": 2, "pred_mem_mb": 1000, "admitted_at": now - 30}
        self.assertEqual(c.held_reserved_mb([rec], now=now), 1000.0)
        # Past RESERVE_S (default 60) it reserves nothing.
        rec["admitted_at"] = now - 70
        self.assertEqual(c.held_reserved_mb([rec], now=now), 0.0)
        # Weight 1 (test phase) reserves nothing.
        self.assertEqual(c.held_reserved_mb([{"weight": 1, "pred_mem_mb": 1000,
                                              "admitted_at": now}], now=now), 0.0)
        # The window comes from the env; 0 disables the reservation.
        with mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_RESERVE_S": "200"}):
            self.assertEqual(c.held_reserved_mb([rec], now=now), 1000.0)
        rec["admitted_at"] = now
        with mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_RESERVE_S": "0"}):
            self.assertEqual(c.held_reserved_mb([rec], now=now), 0.0)

    def test_new_defaults_and_guard_floor_not_above_admission_floor(self) -> None:
        c = self.load()
        big = {"total_mb": 65536}
        self.assertEqual(c.min_avail_mb(big), 6144.0)
        self.assertEqual(c.guard_floor_mb(big), 4096.0)
        for total in (4096, 16384, 65536):
            p = {"total_mb": total}
            self.assertLessEqual(c.guard_floor_mb(p), c.min_avail_mb(p))
        self.assertEqual(c.guard_floor_mb(None), 4096.0)
        with mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_GUARD_FLOOR_MB": "3000"}):
            self.assertEqual(c.guard_floor_mb(big), 3000.0)
        rec = {"weight": 2, "pred_mem_mb": 1000, "admitted_at": 1_000_000.0 - 90}
        self.assertEqual(c.held_reserved_mb([rec], now=1_000_000.0), 0.0)

    def test_second_admission_within_settle_window_is_refused(self) -> None:
        c = self.load()
        os.environ["NUCLEOS_HEAVY_SETTLE_S"] = "8"
        plenty = {"logical": 32, "total_mb": 65000, "avail_mb": 60000, "busy_cores": 0}
        ok, adm = c.dynamic_fit(1, plenty, 5.0, 12, True, head_pred_mem_mb=1000,
                                head_pred_cores=1.0)
        self.assertFalse(ok)
        self.assertEqual(adm["why"], ["settle"])
        ok, _ = c.dynamic_fit(1, plenty, 9.0, 12, True)
        self.assertTrue(ok)
        os.environ["NUCLEOS_HEAVY_SETTLE_S"] = "0"
        ok, _ = c.dynamic_fit(1, plenty, 0.0, 12, True)
        self.assertTrue(ok)

    def test_followers_are_not_granted_while_settling(self) -> None:
        spec = importlib.util.spec_from_file_location("heavy_followers_under_test", HEAVY)
        heavy = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(heavy)
        c = self.load()
        with mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_SETTLE_S": "20"}):
            self.assertEqual(heavy._grant_followers(
                c, Path(tempfile.gettempdir()), [("a", {}), ("b", {})], 1, 2, True, None, None), 0)

    def test_cargo_jobs_env_rule(self) -> None:
        spec = importlib.util.spec_from_file_location("heavy_cargojobs_under_test", HEAVY)
        heavy = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(heavy)
        with mock.patch.dict(os.environ, {}, clear=False):
            os.environ.pop("NUCLEOS_HEAVY_CARGO_JOBS", None)
            cargo = ["cargo", "test", "-p", "x"]
            # Auto, four cargo jobs held: ceil(pred) clamped to [share 16 // 4, logical].
            for pred, want in ((0.2, 4), (6.1, 7), (50.0, 16)):
                env: dict = {}
                self.assertEqual(heavy.apply_cargo_jobs(env, cargo, pred, 16, cargo_held=4), want)
                self.assertEqual(env["CARGO_BUILD_JOBS"], str(want))
            env = {}
            self.assertEqual(heavy.apply_cargo_jobs(env, cargo, None, 16, cargo_held=4), 4)
            # The caller's own choices win.
            env = {"CARGO_BUILD_JOBS": "3"}
            self.assertIsNone(heavy.apply_cargo_jobs(env, cargo, 9.0, 16))
            self.assertEqual(env["CARGO_BUILD_JOBS"], "3")
            for flag in (["-j", "2"], ["-j2"], ["--jobs", "2"], ["--jobs=2"]):
                env = {}
                self.assertIsNone(heavy.apply_cargo_jobs(env, ["cargo", "build", *flag], 9.0, 16))
                self.assertNotIn("CARGO_BUILD_JOBS", env)
            # A -j after `--` belongs to the test binary, not cargo.
            env = {}
            self.assertEqual(heavy.apply_cargo_jobs(env, ["cargo", "test", "--", "-j2"], 1.0, 16), 16)
            # Not cargo: untouched.
            env = {}
            self.assertIsNone(heavy.apply_cargo_jobs(env, ["npm", "test"], 9.0, 16))
            # Knob: fixed value, and 0 = off.
            os.environ["NUCLEOS_HEAVY_CARGO_JOBS"] = "6"
            env = {}
            self.assertEqual(heavy.apply_cargo_jobs(env, cargo, 20.0, 16), 6)
            os.environ["NUCLEOS_HEAVY_CARGO_JOBS"] = "0"
            env = {}
            self.assertIsNone(heavy.apply_cargo_jobs(env, cargo, 20.0, 16))
            self.assertNotIn("CARGO_BUILD_JOBS", env)

    def test_update_own_held_keeps_mtime_and_ignores_foreign_record(self) -> None:
        spec = importlib.util.spec_from_file_location("heavy_ownheld_under_test", HEAVY)
        heavy = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(heavy)
        tmp = Path(tempfile.mkdtemp(prefix="heavy-ownheld-"))
        self.addCleanup(shutil.rmtree, tmp, True)
        (tmp / "held").mkdir()
        path = tmp / "held" / str(os.getpid())
        path.write_text(json.dumps({"pid": os.getpid(), "ctime": 7, "weight": 2}))
        os.utime(path, (1_000_000, 1_000_000))
        self.assertTrue(heavy._update_own_held(tmp, 7, {"peak_mb_so_far": 123.4}))
        rec = json.loads(path.read_text())
        self.assertEqual(rec["peak_mb_so_far"], 123.4)
        self.assertEqual(rec["weight"], 2)
        self.assertEqual(int(path.stat().st_mtime), 1_000_000)
        # Another process's record (different ctime) is never touched; a missing one never created.
        self.assertFalse(heavy._update_own_held(tmp, 8, {"peak_mb_so_far": 1}))
        path.unlink()
        self.assertFalse(heavy._update_own_held(tmp, 7, {"peak_mb_so_far": 1}))
        self.assertFalse(path.exists())

    def test_update_own_held_try_once_skips_quietly_while_suspended_path_waits(self) -> None:
        spec = importlib.util.spec_from_file_location("heavy_tryonce_under_test", HEAVY)
        heavy = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(heavy)
        tmp = Path(tempfile.mkdtemp(prefix="heavy-tryonce-"))
        self.addCleanup(shutil.rmtree, tmp, True)
        (tmp / "held").mkdir()
        path = tmp / "held" / str(os.getpid())
        path.write_text(json.dumps({"pid": os.getpid(), "ctime": 7, "weight": 2}))
        with heavy.Mutex(tmp):  # another holder
            t0 = time.time()
            self.assertFalse(heavy._update_own_held(tmp, 7, {"peak_mb_so_far": 9}, wait=0))
            self.assertLess(time.time() - t0, 0.5)
        self.assertNotIn("peak_mb_so_far", json.loads(path.read_text()))
        self.assertFalse((tmp / "mutex.jsonl").exists())  # no `timeout` row for the skip
        # The default (suspended path) still waits for the holder and then writes.
        gate = heavy.Mutex(tmp)
        gate.acquire()
        threading.Timer(0.3, gate.release).start()
        t0 = time.time()
        self.assertTrue(heavy._update_own_held(tmp, 7, {"suspended": True}))
        self.assertGreaterEqual(time.time() - t0, 0.2)
        self.assertTrue(json.loads(path.read_text())["suspended"])

    def test_dynamic_fit_adm_reports_why(self) -> None:
        c = self.load()
        os.environ["NUCLEOS_HEAVY_MIN_AVAIL_MB"] = "1536"
        # Admitted: empty why, new keys present.
        ok, adm = c.dynamic_fit(1, self.probe(2), 100.0, 4, True)
        self.assertTrue(ok)
        self.assertEqual(adm["why"], [])
        self.assertEqual(adm["busy_cores"], 2)
        self.assertEqual(adm["held_pred"], 0.0)
        # Each failing condition alone.
        ok, adm = c.dynamic_fit(1, self.probe(2, avail=500), 100.0, 4, True)
        self.assertEqual(adm["why"], ["ram"])
        ok, adm = c.dynamic_fit(1, self.probe(11.5), 100.0, 4, True)
        self.assertEqual(adm["why"], ["idle"])
        ok, adm = c.dynamic_fit(1, self.probe(2, avail=6000), 0.0, 4, True)
        self.assertEqual(adm["why"], ["settle"])
        ok, adm = c.dynamic_fit(4, self.probe(0), 100.0, 4, True)
        self.assertEqual(adm["why"], ["ceiling"])
        # held_pred reported rounded.
        ok, adm = c.dynamic_fit(1, self.probe(2), 100.0, 4, True, held_pred_cores=5.04)
        self.assertEqual(adm["held_pred"], 5.0)
        # Combinations list every failing condition.
        ok, adm = c.dynamic_fit(1, self.probe(11.5, avail=500), 100.0, 4, True)
        self.assertEqual(sorted(adm["why"]), ["idle", "ram"])
        ok, adm = c.dynamic_fit(4, self.probe(11.5, avail=500), 0.0, 4, True)
        self.assertEqual(sorted(adm["why"]), ["ceiling", "idle", "ram", "settle"])
        # Alone and static fallback never carry a reason.
        _, adm = c.dynamic_fit(0, self.probe(2), 0.0, 4, False)
        self.assertEqual(adm["why"], [])
        _, adm = c.dynamic_fit(1, None, 100.0, 4, False)
        self.assertEqual(adm["why"], [])
        # Disk rule.
        ok, adm = c.dynamic_fit(1, self.probe(2), 100.0, 4, True, disk={"busy_pct": 97})
        self.assertFalse(ok)
        self.assertEqual(adm["why"], ["disk"])

    def test_denial_is_logged_and_rate_limited(self) -> None:
        spec = importlib.util.spec_from_file_location("heavy_denial_under_test", HEAVY)
        heavy = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(heavy)
        tmp = Path(tempfile.mkdtemp(prefix="heavy-denial-"))
        self.addCleanup(shutil.rmtree, tmp, True)
        log = heavy.DenialLog(tmp, every_s=30.0)
        t0 = 1_000_000.0
        adm = {"mode": "dynamic", "rule": "room", "why": ["idle"]}
        path = tmp / "denials.jsonl"
        self.assertTrue(log.note("test", adm, now=t0))
        rows = read_jsonl(path)
        self.assertEqual(len(rows), 1)
        self.assertEqual(rows[0]["cls"], "test")
        self.assertEqual(rows[0]["adm"], adm)
        self.assertIn("held_n", rows[0])
        self.assertIn("ts", rows[0])
        # Same reason within the interval: rate-limited.
        self.assertFalse(log.note("test", adm, now=t0 + 5))
        self.assertEqual(len(read_jsonl(path)), 1)
        # A changed reason is written at once.
        adm2 = {**adm, "why": ["idle", "settle"]}
        self.assertTrue(log.note("test", adm2, now=t0 + 6))
        self.assertEqual(len(read_jsonl(path)), 2)
        # Same reason again after the interval.
        self.assertTrue(log.note("test", adm2, now=t0 + 6 + 31))
        self.assertEqual(len(read_jsonl(path)), 3)

    def test_denial_log_fails_open(self) -> None:
        spec = importlib.util.spec_from_file_location("heavy_denial_open_under_test", HEAVY)
        heavy = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(heavy)
        tmp = Path(tempfile.mkdtemp(prefix="heavy-denial-"))
        self.addCleanup(shutil.rmtree, tmp, True)
        blocker = tmp / "file"
        blocker.write_text("x")
        log = heavy.DenialLog(blocker / "sub")  # parent is a regular file: the write raises
        log.note("test", {"mode": "dynamic", "rule": "room", "why": ["idle"]}, now=1_000_000.0)

    def _denial_log(self):
        spec = importlib.util.spec_from_file_location("heavy_denial_cap_under_test", HEAVY)
        heavy = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(heavy)
        tmp = Path(tempfile.mkdtemp(prefix="heavy-denial-"))
        self.addCleanup(shutil.rmtree, tmp, True)
        return tmp, heavy.DenialLog(tmp, every_s=30.0)

    def test_denial_log_rotates_at_the_cap(self) -> None:
        tmp, log = self._denial_log()
        path = tmp / "denials.jsonl"
        with mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_DENIALS_MAX_BYTES": "200"}):
            for i in range(6):  # a different reason set each time bypasses the rate limit
                self.assertTrue(log.note("test", {"why": [f"r{i}"]}, now=1_000_000.0 + i))
        old = tmp / "denials.jsonl.1"
        self.assertTrue(old.exists())
        # The size is checked before the append, so the cap overshoots by at most one row.
        self.assertLess(path.stat().st_size, 200 + 100)
        kept = read_jsonl(old) + read_jsonl(path)
        self.assertEqual(kept[-1]["adm"]["why"], ["r5"])
        self.assertGreaterEqual(len(kept), 2)

    def test_denial_log_garbage_cap_uses_default(self) -> None:
        tmp, log = self._denial_log()
        with mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_DENIALS_MAX_BYTES": "banana"}):
            for i in range(6):
                log.note("test", {"why": [f"r{i}"]}, now=1_000_000.0 + i)
        self.assertFalse((tmp / "denials.jsonl.1").exists())
        self.assertEqual(len(read_jsonl(tmp / "denials.jsonl")), 6)

    def test_denial_log_rotation_failure_still_appends(self) -> None:
        tmp, log = self._denial_log()
        with mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_DENIALS_MAX_BYTES": "50"}):
            self.assertTrue(log.note("test", {"why": ["a"]}, now=1_000_000.0))
            with mock.patch("os.replace", side_effect=OSError("busy")):
                self.assertTrue(log.note("test", {"why": ["b"]}, now=1_000_001.0))
        self.assertEqual(len(read_jsonl(tmp / "denials.jsonl")), 2)

    # 9
    def test_dynamic_fit_idle_cores_and_none_busy(self) -> None:
        c = self.load()
        # Pin the old 1536 MB floor so the 6000 MB case below still exercises the settle window.
        os.environ["NUCLEOS_HEAVY_MIN_AVAIL_MB"] = "1536"
        # 11.5 of 12 cores busy: 0.5 idle, under the 1.0 default.
        ok, adm = c.dynamic_fit(1, self.probe(11.5), 100.0, 4, True)
        self.assertFalse(ok)
        self.assertEqual(adm["rule"], "room")
        self.assertEqual(adm["idle_cores"], 0.5)
        # 2 busy: 10 idle.
        ok, adm = c.dynamic_fit(1, self.probe(2), 100.0, 4, True)
        self.assertTrue(ok)
        self.assertEqual(adm["rule"], "room")
        self.assertEqual(adm["idle_cores"], 10.0)
        self.assertEqual(adm["held_n"], 1)
        self.assertEqual(adm["mode"], "dynamic")
        self.assertEqual(set(adm), ADM_KEYS)
        # busy_cores unknown: the CPU condition is skipped, RAM and settle still decide.
        ok, adm = c.dynamic_fit(1, self.probe(None), 100.0, 4, True)
        self.assertTrue(ok)
        self.assertIsNone(adm["idle_cores"])
        ok, _ = c.dynamic_fit(1, self.probe(None, avail=500), 100.0, 4, True)
        self.assertFalse(ok)
        ok, _ = c.dynamic_fit(1, self.probe(None), 0.0, 4, True)
        self.assertFalse(ok)
        # The settle window is never waived, however much is free (20 of 32 GB, 10 of 12 idle).
        ok, _ = c.dynamic_fit(1, self.probe(2), 0.0, 4, True)
        self.assertFalse(ok)
        ok, _ = c.dynamic_fit(1, self.probe(2), 20.0, 4, True)
        self.assertTrue(ok)
        ok, _ = c.dynamic_fit(1, self.probe(10), 0.0, 4, True)
        self.assertFalse(ok)
        # Nothing held: alone, whatever the probe says.
        ok, adm = c.dynamic_fit(0, self.probe(11.9, avail=10), 0.0, 4, False)
        self.assertTrue(ok)
        self.assertEqual(adm["rule"], "alone")
        # At the ceiling: never, however idle.
        ok, _ = c.dynamic_fit(4, self.probe(0), 100.0, 4, True)
        self.assertFalse(ok)
        # No probe: the static decision stands.
        ok, adm = c.dynamic_fit(1, None, 0.0, 4, True)
        self.assertTrue(ok)
        self.assertEqual(adm["rule"], "static_fallback")
        ok, adm = c.dynamic_fit(1, None, 100.0, 4, False)
        self.assertFalse(ok)
        self.assertEqual(adm["rule"], "static_fallback")

    # T4
    def test_dynamic_max_jobs_default_and_invalid(self) -> None:
        c = self.load()
        self.assertEqual(c.dynamic_max_jobs(), 12)
        os.environ["NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS"] = "7"
        self.assertEqual(c.dynamic_max_jobs(), 7)
        for bad in ("abc", "0", "-3", "4.5", ""):
            os.environ["NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS"] = bad
            self.assertEqual(c.dynamic_max_jobs(), 12, bad)

    # T5
    def test_dynamic_ceiling_and_idle_floor(self) -> None:
        c = self.load()
        ceiling = 8  # explicit: the default ceiling is 12
        idle = self.probe(2)
        ok, _ = c.dynamic_fit(7, idle, 100.0, ceiling, True)
        self.assertTrue(ok)
        ok, adm = c.dynamic_fit(8, idle, 100.0, ceiling, True)
        self.assertFalse(ok)
        self.assertEqual(adm["rule"], "room")
        # 11.5 of 12 cores busy: the idle-core floor still holds below the ceiling.
        ok, _ = c.dynamic_fit(5, self.probe(11.5), 100.0, ceiling, True)
        self.assertFalse(ok)

    # T6
    def test_min_avail_default_is_10gb_clamped_to_quarter_of_total(self) -> None:
        c = self.load()

        def probe(total, avail):
            return {"logical": 12, "total_mb": total, "avail_mb": avail, "busy_cores": 2}

        # 64 GB box: the floor is 6 GB (6144 MB).
        ok, _ = c.dynamic_fit(1, probe(65536, 5000), 100.0, 8, True)
        self.assertFalse(ok)
        ok, _ = c.dynamic_fit(1, probe(65536, 7000), 100.0, 8, True)
        self.assertTrue(ok)
        # 16 GB box: a quarter of the total (4096 MB) is lower than 6 GB.
        ok, _ = c.dynamic_fit(1, probe(16384, 5000), 100.0, 8, True)
        self.assertTrue(ok)
        ok, _ = c.dynamic_fit(1, probe(16384, 3000), 100.0, 8, True)
        self.assertFalse(ok)
        # An explicit env value is used verbatim, with no clamp.
        os.environ["NUCLEOS_HEAVY_MIN_AVAIL_MB"] = "2000"
        ok, _ = c.dynamic_fit(1, probe(65536, 3000), 100.0, 8, True)
        self.assertTrue(ok)

    # T7
    def test_dynamic_max_jobs_scales_with_the_machines_ram(self) -> None:
        c = self.load()

        def p(total):
            return {"logical": 32, "total_mb": total, "avail_mb": 20000, "busy_cores": 2}

        for total, want in ((65536, 11), (65400, 11), (49152, 8), (32768, 5),
                            (16384, 4), (8192, 4)):
            self.assertEqual(c.dynamic_max_jobs(p(total)), want, total)
        self.assertEqual(c.dynamic_max_jobs({"logical": 32}), 12)
        self.assertEqual(c.dynamic_max_jobs(None), 12)
        self.assertEqual(c.dynamic_max_jobs(), 12)
        # No 12 cap any more: a big machine derives min(logical // 2, round(total / 6144)).
        self.assertEqual(c.dynamic_max_jobs(
            {"logical": 64, "total_mb": 131072, "avail_mb": 90000, "busy_cores": 2}), 21)
        # Few cores bound it before the RAM does: 8 logical -> 4 (RAM alone would say 11).
        self.assertEqual(c.dynamic_max_jobs(
            {"logical": 8, "total_mb": 65536, "avail_mb": 40000, "busy_cores": 2}), 4)
        # 12 logical (half = 6) and 32000 MB (round 5.2 = 5): RAM is the tighter bound.
        self.assertEqual(c.dynamic_max_jobs(self.probe(2)), 5)
        # An explicit env value is used verbatim, whatever the probe.
        os.environ["NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS"] = "9"
        self.assertEqual(c.dynamic_max_jobs(p(16384)), 9)

    # T8
    def test_from_eight_held_the_settle_window_is_never_waived(self) -> None:
        c = self.load()
        p = {"logical": 32, "total_mb": 65536, "avail_mb": 60000, "busy_cores": 2}
        ok, _ = c.dynamic_fit(7, p, 0.0, 12, True)
        self.assertFalse(ok)  # no 25 % waiver any more, at any held count
        ok, _ = c.dynamic_fit(7, p, 100.0, 12, True)
        self.assertTrue(ok)
        ok, adm = c.dynamic_fit(8, p, 0.0, 12, True)
        self.assertFalse(ok)
        self.assertEqual(adm["rule"], "room")
        ok, _ = c.dynamic_fit(8, p, 100.0, 12, True)
        self.assertTrue(ok)
        ok, _ = c.dynamic_fit(11, p, 0.0, 12, True)
        self.assertFalse(ok)


if __name__ == "__main__":
    unittest.main()
