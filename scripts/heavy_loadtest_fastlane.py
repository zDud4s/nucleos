#!/usr/bin/env python3
"""Load test of the broker's fast lane and queue dedup (spec 2026-12-06-broker-espera-agnostica,
section 3.5 scenarios (a) and (b), acceptance 13-17).

Runs this checkout's `heavy.py` against a throwaway state dir. No cargo runs: every job is a
synthetic queue entry whose "cargo" is a fake launcher that only sleeps, each in its own throwaway
git repo. The target-dir pool is off and static admission is used.

    python scripts/heavy_loadtest_fastlane.py --scenario a|b|all [--out report.json]

(a) `--long` long jobs fill the regular slots and a queue of 30 or more, then `--short` short jobs
    arrive. Run twice, with the fast lane and without it. Checks: p95 wait of the short jobs < 2 min
    (13); median run_s of the long jobs at most 5% worse with the lane (14); no sample with a fast-lane
    job running and the disk busy above the gate (15).
(b) Behind a blocker: the same request repeated, then the same request on an altered tree, repeated.
    Checks: no two queued entries per (worktree, argv, tree hash), the old waiters get the new run's
    result or an explicit "superseded" (16); no queued entry holds a worktree lock (17).

Limit of (14): sleeping jobs do no disk or CPU work, so it shows that the lane's scheduling does not
slow long jobs, not what a real fast compile costs them.

The `check_*` functions are pure (unit tests: scripts/heavy_tests/test_heavy_loadtest_fastlane.py).
Exit 0 when every check passes, 1 otherwise.
"""

from __future__ import annotations

import argparse
import json
import math
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
HEAVY = HERE / "heavy.py"

P95_WAIT_LIMIT_S = 120.0
MIN_QUEUE_DEPTH = 30
MAX_RUN_WORSENING = 0.05
GATE_DEFAULT = 90.0  # the broker's NUCLEOS_HEAVY_DISK_BUSY_PCT default
EXIT_SUPERSEDED = 76
NO_FAST_S = "0.001"  # NUCLEOS_HEAVY_FAST_S that nothing is predicted under: the lane is off


def _nearest_rank(values, p: float) -> float:
    s = sorted(values)
    return s[max(0, math.ceil(p / 100.0 * len(s)) - 1)]


def _shared_percentile():
    """`percentile` of scripts/heavy_loadtest.py when that file exists and agrees with ours on a
    sample, else the local nearest-rank one."""
    try:
        if str(HERE) not in sys.path:
            sys.path.insert(0, str(HERE))
        from heavy_loadtest import percentile as shared  # noqa: PLC0415
        if shared([1, 2, 3, 4], 50) == _nearest_rank([1, 2, 3, 4], 50):
            return shared
    except Exception:
        pass
    return _nearest_rank


percentile = _shared_percentile()


# ----------------------------------------------------------------------------- pure checks


def _verdict(ok: bool, **fields) -> dict:
    return {"ok": bool(ok), **fields}


def check_fast_wait(waits, queue_depth: int, limit_s: float = P95_WAIT_LIMIT_S,
                    min_depth: int = MIN_QUEUE_DEPTH) -> dict:
    """Acceptance 13. `waits`: seconds from submission to start of each short job, None for one
    that never started (a failure). Needs a queue of at least `min_depth`."""
    done = [w for w in waits if w is not None]
    missing = len(waits) - len(done)
    p95 = percentile(done, 95) if done else None
    return _verdict(p95 is not None and not missing and p95 < limit_s and queue_depth >= min_depth,
                    p95_wait_s=p95, limit_s=limit_s, jobs=len(waits), never_started=missing,
                    queue_depth=queue_depth, min_depth=min_depth)


def check_long_run(with_lane, without_lane, max_worsening: float = MAX_RUN_WORSENING) -> dict:
    """Acceptance 14: median run_s of the long jobs with the lane vs without it."""
    if not with_lane or not without_lane:
        return _verdict(False, reason="no long-job run_s in one of the arms",
                        n_with=len(with_lane), n_without=len(without_lane))
    a, b = statistics.median(with_lane), statistics.median(without_lane)
    if b <= 0:
        return _verdict(False, reason="baseline median is not positive", median_without_s=b)
    worse = (a - b) / b
    return _verdict(worse <= max_worsening + 1e-9, median_with_s=a, median_without_s=b,
                    worsening=round(worse, 4), max_worsening=max_worsening,
                    n_with=len(with_lane), n_without=len(without_lane))


def check_disk(samples, gate: float = GATE_DEFAULT) -> dict:
    """Acceptance 15. `samples`: {"busy_pct": float|None, "fast_running": int}. A violation is a
    sample with a fast-lane job running and the disk busy above the gate (whoever caused the load:
    the conservative reading). Passing needs at least one such sample with a known disk busy,
    otherwise nothing was observed."""
    with_fast = [s for s in samples if s.get("fast_running")]
    known = [s for s in with_fast if s.get("busy_pct") is not None]
    bad = [s for s in known if s["busy_pct"] > gate]
    busy = [s["busy_pct"] for s in samples if s.get("busy_pct") is not None]
    return _verdict(bool(known) and not bad, gate=gate, samples=len(samples),
                    samples_with_fast=len(with_fast), samples_with_fast_known=len(known),
                    violations=len(bad), max_busy_pct=max(busy) if busy else None)


def duplicate_entries(entries) -> list:
    """Dedup keys held by more than one distinct queued entry of one snapshot. `entries`:
    {"id", "dedup_key", ...}; the same id seen twice (moving between queue/ and a lock's waiters)
    is one entry."""
    ids: dict = {}
    for e in entries:
        if e.get("dedup_key"):
            ids.setdefault(e["dedup_key"], set()).add(e["id"])
    return sorted(k for k, v in ids.items() if len(v) > 1)


def check_no_duplicates(snapshots) -> dict:
    """Acceptance 16, first half: 0 duplicates in every snapshot. A queued entry without a dedup
    key cannot be shown unique, so it fails too; so does a run that never saw a queued entry."""
    dups: set = set()
    unstamped: set = set()
    seen = 0
    for snap in snapshots:
        queued = snap.get("queued", [])
        seen += len(queued)
        dups.update(duplicate_entries(queued))
        unstamped.update(e["id"] for e in queued if not e.get("dedup_key"))
    return _verdict(seen > 0 and not dups and not unstamped, duplicate_keys=len(dups),
                    unstamped_entries=len(unstamped), snapshots=len(snapshots))


def check_superseded(old_waiters, new_waiters, new_exit: int) -> dict:
    """Acceptance 16, second half. Each waiter: {"exit": int|None, "stderr": str}. A waiter of the
    old tree ends with the new run's exit, or with exit 76 and an explicit "superseded"; every
    waiter of the new tree ends with the new run's exit."""
    def old_ok(w):
        return w.get("exit") == new_exit or (
            w.get("exit") == EXIT_SUPERSEDED and "superseded" in w.get("stderr", ""))

    bad_old = [w.get("exit") for w in old_waiters if not old_ok(w)]
    bad_new = [w.get("exit") for w in new_waiters if w.get("exit") != new_exit]
    return _verdict(bool(old_waiters) and bool(new_waiters) and not bad_old and not bad_new,
                    old_waiters=len(old_waiters), new_waiters=len(new_waiters),
                    bad_old_exits=bad_old, bad_new_exits=bad_new)


def queued_lock_holders(snapshot: dict) -> list:
    """Pids that are queued (and not admitted) yet own a worktree lock in one snapshot:
    {"queued": [{"id", "pid"}], "lock_pids": [...], "held_pids": [...]}."""
    queued = {e.get("pid") for e in snapshot.get("queued", [])}
    held = set(snapshot.get("held_pids", []))
    return sorted((queued - held) & set(snapshot.get("lock_pids", [])))


def check_no_queued_lock(snapshots) -> dict:
    """Acceptance 17. Needs at least one snapshot with something queued."""
    bad: set = set()
    observed = 0
    for snap in snapshots:
        observed += bool(snap.get("queued"))
        bad.update(queued_lock_holders(snap))
    return _verdict(observed > 0 and not bad, queued_lock_holders=sorted(bad),
                    snapshots_with_queue=observed)


# ----------------------------------------------------------------------------- harness

FAKE_CARGO = r'''
import os, pathlib, sys, time

if "metadata" in sys.argv[1:] or "clean" in sys.argv[1:]:
    sys.exit(0)
d = pathlib.Path(os.environ["LOADTEST_DIR"])
tag = sys.argv[-1]
with open(d / "order.txt", "a") as f:
    f.write(tag + "\n")
(d / (tag + ".start")).write_text(repr(time.time()))
secs = d / (tag + ".secs")
end = time.time() + float(secs.read_text()) if secs.exists() else None
while end is None or time.time() < end:
    if (d / (tag + ".stop")).exists() or (d / "all.stop").exists():
        break
    time.sleep(0.1)
code = d / (tag + ".exit")
sys.exit(int(code.read_text()) if code.exists() else 0)
'''


def _read_dir(directory: Path) -> list:
    """(path, record) of every readable record of a state subdirectory. Never reaps."""
    out = []
    try:
        files = list(directory.iterdir())
    except OSError:
        return out
    for f in files:
        try:
            rec = json.loads(f.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            continue
        if isinstance(rec, dict) and "pid" in rec:
            out.append((f, rec))
    return out


def _queued(state: Path) -> dict:
    """id (`<epoch_ns>-<pid>`) -> entry, over queue/ and every lock's waiters."""
    found = {}
    for d in [state / "queue", *state.glob("wt/*.waiters")]:
        for f, rec in _read_dir(d):
            if f.name.count("-") < 2 or rec.get("superseded"):
                continue
            eid = f.name.split("-", 1)[1]
            found[eid] = {"id": eid, "pid": rec["pid"], "dedup_key": rec.get("dedup_key"),
                          "tree_hash": rec.get("tree_hash")}
    return found


def snapshot(state: Path) -> dict:
    """One look at the broker state. The queue is read before and after the locks and only the
    entries present both times count, so an admission in between is not seen as "queued with a
    lock"; the held records are read last for the same reason."""
    before = _queued(state)
    locks = []
    for f in state.glob("wt/*.lock"):
        try:
            locks.append(json.loads(f.read_text(encoding="utf-8"))["pid"])
        except (OSError, ValueError, KeyError, TypeError):
            continue
    after = _queued(state)
    held = [rec for _, rec in _read_dir(state / "held")]
    return {"queued": [e for k, e in after.items() if k in before], "lock_pids": locks,
            "held_pids": [r["pid"] for r in held],
            "fast_running": sum(r.get("lane") == "fast" for r in held)}


class Bench:
    """One isolated broker: state dir, fake cargo, throwaway worktrees and the jobs in it."""

    def __init__(self, slots: int, fake_disk: float | None, gate: float, extra_env=None):
        self.tmp = Path(os.path.realpath(tempfile.mkdtemp(prefix="heavy-lt-")))
        self.state = self.tmp / "state"
        self.marks = self.tmp / "marks"
        self.state.mkdir()
        self.marks.mkdir()
        self.jobs: list = []
        self.snapshots: list = []
        script = self.tmp / "fake_cargo.py"
        script.write_text(FAKE_CARGO, encoding="utf-8")
        if os.name == "nt":
            self.cargo = self.tmp / "cargo.cmd"
            self.cargo.write_text(
                f'@echo off\r\n"{sys.executable}" "{script}" %*\r\nexit /b %ERRORLEVEL%\r\n',
                encoding="utf-8")
        else:
            self.cargo = self.tmp / "cargo"
            self.cargo.write_text(f'#!/bin/sh\nexec "{sys.executable}" "{script}" "$@"\n',
                                  encoding="utf-8")
            self.cargo.chmod(0o755)
        drop = ("NUCLEOS_HEAVY", "CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR")
        self.env = {k: v for k, v in os.environ.items() if not k.startswith(drop)}
        self.env.update(
            NUCLEOS_HEAVY_LOCAL="1", NUCLEOS_HEAVY_DIR=str(self.state),
            NUCLEOS_HEAVY_CAPACITY=str(2 * slots),  # a cargo job weighs 2
            NUCLEOS_HEAVY_ADMISSION="static", NUCLEOS_HEAVY_FAILFIRST="0",
            NUCLEOS_HEAVY_TARGET="0", NUCLEOS_HEAVY_DISK_BUSY_PCT=str(gate),
            LOADTEST_DIR=str(self.marks))
        if fake_disk is not None:
            self.env["NUCLEOS_HEAVY_FAKE_DISK"] = json.dumps({"busy_pct": fake_disk})
        self.env.update(extra_env or {})
        self.fake_disk = fake_disk

    def repo(self, name: str) -> Path:
        path = self.tmp / name
        path.mkdir()
        (path / "src.txt").write_text("one\n", encoding="utf-8")
        for args in (["init", "-q"], ["add", "-A"], ["commit", "-q", "-m", "one"]):
            subprocess.run(["git", "-C", str(path), "-c", "user.name=t", "-c", "user.email=t@t",
                            "-c", "commit.gpgsign=false", *args], check=True, capture_output=True)
        return path

    def argv(self, tag: str) -> list:
        return [str(self.cargo), "check", tag]

    def seed_history(self, tag: str, repo: Path, run_s: float) -> None:
        row = {"kind": "cargo", "argv": self.argv(tag), "worktree": str(repo), "run_s": run_s}
        with open(self.state / "log.jsonl", "a", encoding="utf-8") as f:
            f.write((json.dumps(row) + "\n") * 3)

    def submit(self, tag: str, repo: Path) -> dict:
        err = self.tmp / f"job-{len(self.jobs)}.err"
        with open(err, "wb") as ef:
            proc = subprocess.Popen(
                [sys.executable, str(HEAVY), "--prio", "1", "--kind", "cargo", "--",
                 *self.argv(tag)],
                env=self.env, cwd=str(repo), stdout=subprocess.DEVNULL, stderr=ef)
        job = {"tag": tag, "proc": proc, "err": err, "submitted": time.time()}
        self.jobs.append(job)
        return job

    def started_at(self, tag: str) -> float | None:
        try:
            return float((self.marks / f"{tag}.start").read_text())
        except (OSError, ValueError):
            return None

    def sample(self, disk: bool = False) -> dict:
        snap = snapshot(self.state)
        if disk:
            snap["busy_pct"] = self.disk_busy()
        self.snapshots.append(snap)
        return snap

    def disk_busy(self) -> float | None:
        if self.fake_disk is not None:
            return self.fake_disk
        try:
            if str(HERE) not in sys.path:
                sys.path.insert(0, str(HERE))
            from heavy_cost import disk_probe  # noqa: PLC0415
            d = disk_probe(paths=(str(self.tmp),))
            return d.get("busy_pct") if d else None
        except Exception:
            return None

    def wait(self, pred, timeout: float, what: str) -> None:
        """Sample until `pred()`; raise TimeoutError after `timeout` seconds."""
        deadline = time.time() + timeout
        while not pred():
            if time.time() >= deadline:
                raise TimeoutError(what)
            self.sample()
            time.sleep(0.2)

    def result(self, job: dict, timeout: float = 120.0) -> dict:
        try:
            code = job["proc"].wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            code = None
        return {"exit": code, "stderr": job["err"].read_text(encoding="utf-8", errors="replace")}

    def run_s_by_tag(self) -> dict:
        """tag -> run_s from the log rows of real runs (seeded rows have no `exit`)."""
        out = {}
        try:
            lines = (self.state / "log.jsonl").read_text(encoding="utf-8").splitlines()
        except OSError:
            return out
        for line in lines:
            try:
                row = json.loads(line)
                if "exit" in row and row.get("run_s"):
                    out[row["argv"][-1]] = float(row["run_s"])
            except (ValueError, KeyError, IndexError, TypeError):
                continue
        return out

    def close(self) -> None:
        (self.marks / "all.stop").write_text("x")
        for job in self.jobs:
            if job["proc"].poll() is None:
                job["proc"].kill()  # a waiter still queued: nothing of it is worth waiting for
            try:
                job["proc"].wait(timeout=30)
            except subprocess.TimeoutExpired:
                pass
        time.sleep(0.5)  # let the sleepers see all.stop before their dir goes
        shutil.rmtree(self.tmp, True)


def run_arm(opts, fast_lane: bool) -> dict:
    """One arm of scenario (a)."""
    extra = {} if fast_lane else {"NUCLEOS_HEAVY_FAST_S": NO_FAST_S}
    b = Bench(opts.slots, opts.fake_disk, opts.gate, extra)
    try:
        longs = [(f"long{i}", b.repo(f"wt-long{i}")) for i in range(opts.long)]
        shorts = [(f"short{i}", b.repo(f"wt-short{i}")) for i in range(opts.short)]
        for tag, repo in longs:
            (b.marks / f"{tag}.secs").write_text(str(opts.long_s))
        for tag, repo in shorts:
            (b.marks / f"{tag}.secs").write_text(str(opts.short_s))
            b.seed_history(tag, repo, opts.short_s)
        for tag, repo in longs:
            b.submit(tag, repo)
        want = max(0, opts.long - opts.slots)
        b.wait(lambda: len(_queued(b.state)) >= want, 300, "the long jobs never queued")
        depth = len(_queued(b.state))
        short_jobs = [b.submit(tag, repo) for tag, repo in shorts]
        deadline = time.time() + opts.timeout
        while any(j["proc"].poll() is None for j in b.jobs) and time.time() < deadline:
            depth = max(depth, len(b.sample(disk=True)["queued"]))
            time.sleep(opts.sample_s)
        waits = []
        for j in short_jobs:
            start = b.started_at(j["tag"])
            waits.append(None if start is None else start - j["submitted"])
        runs = b.run_s_by_tag()
        return {"waits": waits, "depth": depth, "snapshots": b.snapshots,
                "long_run_s": [runs[t] for t, _ in longs if t in runs],
                "unfinished": sum(j["proc"].poll() is None for j in b.jobs)}
    finally:
        b.close()


def scenario_a(opts) -> dict:
    without = run_arm(opts, fast_lane=False)
    with_lane = run_arm(opts, fast_lane=True)
    return {
        "13_fast_wait_p95": check_fast_wait(with_lane["waits"], with_lane["depth"]),
        "14_long_run_s": check_long_run(with_lane["long_run_s"], without["long_run_s"]),
        "15_disk_busy": check_disk(with_lane["snapshots"], opts.gate),
        "17_no_queued_lock": check_no_queued_lock(with_lane["snapshots"] + without["snapshots"]),
        "info": {"p95_wait_without_lane_s":
                 percentile([w for w in without["waits"] if w is not None], 95)
                 if any(w is not None for w in without["waits"]) else None,
                 "unfinished_jobs": with_lane["unfinished"] + without["unfinished"]},
    }


def scenario_b(opts) -> dict:
    new_exit = 3  # distinctive: a waiter that returns it got it from the run
    b = Bench(1, opts.fake_disk, opts.gate)
    try:
        blocker_repo, repo = b.repo("wt-blocker"), b.repo("wt-same")
        (b.marks / "same.secs").write_text("1")
        (b.marks / "same.exit").write_text(str(new_exit))
        b.submit("blocker", blocker_repo)
        b.wait(lambda: b.started_at("blocker") is not None, 300, "the blocker never started")

        def attached() -> int:
            return len(list(b.state.glob("dedup/*.att/*")))

        old = [b.submit("same", repo)]
        b.wait(lambda: len(_queued(b.state)) == 1, 300, "the first request never queued")
        old_tree = next(iter(_queued(b.state).values()))["tree_hash"]
        for _ in range(opts.repeats - 1):
            old.append(b.submit("same", repo))
        # A broken dedup shows up as extra queued entries instead of attachments.
        b.wait(lambda: attached() + len(_queued(b.state)) >= opts.repeats, 300,
               "the repeats never arrived")

        (repo / "src.txt").write_text("two\n", encoding="utf-8")
        new = [b.submit("same", repo)]
        b.wait(lambda: any(e["tree_hash"] != old_tree for e in _queued(b.state).values()), 300,
               "the altered-tree request never queued")
        already = attached()
        for _ in range(opts.repeats - 1):
            new.append(b.submit("same", repo))
        b.wait(lambda: attached() - already + len(_queued(b.state)) >= opts.repeats, 300,
               "the altered-tree repeats never arrived")
        for _ in range(10):
            b.sample()
            time.sleep(0.2)

        (b.marks / "blocker.stop").write_text("x")
        old_results = [b.result(j) for j in old]
        new_results = [b.result(j) for j in new]
        try:
            runs = (b.marks / "order.txt").read_text().split().count("same")
        except OSError:
            runs = 0
        return {
            "16_no_duplicates": check_no_duplicates(b.snapshots),
            "16_superseded": check_superseded(old_results, new_results, new_exit),
            "17_no_queued_lock": check_no_queued_lock(b.snapshots),
            "info": {"runs_of_repeated_request": runs, "requests": len(old) + len(new)},
        }
    finally:
        b.close()


def passed(report: dict) -> bool:
    """Every check of every scenario is ok (`info` blocks are not checks)."""
    checks = [v for scen in report.values() for k, v in scen.items() if k != "info"]
    return bool(checks) and all(c.get("ok") for c in checks)


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--scenario", choices=("a", "b", "all"), default="all")
    ap.add_argument("--long", type=int, default=34, help="long jobs of (a)")
    ap.add_argument("--short", type=int, default=6, help="short jobs of (a)")
    ap.add_argument("--long-s", type=float, default=60.0)
    ap.add_argument("--short-s", type=float, default=20.0)
    ap.add_argument("--slots", type=int, default=4, help="regular slots of (a)")
    ap.add_argument("--repeats", type=int, default=3, help="identical requests per tree in (b)")
    ap.add_argument("--gate", type=float, default=GATE_DEFAULT, help="disk busy gate %%")
    ap.add_argument("--fake-disk", type=float, default=None,
                    help="disk busy %% shown to the broker and sampled; default: the real disk")
    ap.add_argument("--sample-s", type=float, default=1.0)
    ap.add_argument("--timeout", type=float, default=1800.0, help="per arm of (a)")
    ap.add_argument("--out", help="also write the JSON report here")
    opts = ap.parse_args(argv)
    report = {}
    for name, fn in (("a", scenario_a), ("b", scenario_b)):
        if opts.scenario in (name, "all"):
            try:
                report[name] = fn(opts)
            except TimeoutError as exc:
                report[name] = {"completed": {"ok": False, "reason": str(exc)}}
    text = json.dumps(report, indent=2)
    print(text)
    if opts.out:
        Path(opts.out).write_text(text + "\n", encoding="utf-8")
    return 0 if passed(report) else 1


if __name__ == "__main__":
    sys.exit(main())
