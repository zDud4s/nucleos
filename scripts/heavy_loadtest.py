#!/usr/bin/env python3
"""Load test of the heavy broker's waiting cost (spec 2026-12-06 broker-espera-agnostica, 3.5).

Question: does the number of parked waiters change the speed of the jobs that run, and what do
the waiters cost? Method, with no cargo of its own (the real jobs are whatever `--job` names,
run through the broker):

  1. For each waiter count N (default 0 and 60): park N synthetic waiters, i.e. live entries in
     `<state>/queue/` backed by a sleeping process each, with no work and a priority and arrival
     that sort them behind every real job.
  2. Sample CPU and RSS of every live `queue/` entry's process for `--sample-s` (120 s) with the
     queue stable. That set includes real `heavy.py` waiters if any are there.
  3. Run K identical real jobs (`--job`, one dedicated worktree each from `--worktrees`, one at a
     time so `held_n` matches between phases) and read back the metric line each job wrote to
     `log.jsonl` (queue_depth_at_admission, held_n, cache, slot, affinity_hit, wait_token_s,
     run_s, cpu_s, peak_mem_mb).
  4. Compare the medians of the loaded phase with the N=0 phase (AC 7: run_s and cpu_s within 5 %
     with the same held_n and cache state) and print one JSON report.

Importable and unit-testable: nothing runs at import, and the clock, sleeper, sampler and job
runner are injectable.  Never touches nucleos.db, %LOCALAPPDATA%/nucleos or sccache; pass a
scratch `--state-dir` (NUCLEOS_HEAVY_DIR) to keep the machine's own broker state out of it.
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import os
import statistics
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
TOLERANCE = 0.05  # AC 7: run_s and cpu_s of the loaded phase within 5 % of the idle phase
FAR_FUTURE_NS = 24 * 3600 * 10**9  # synthetic arrival: sorts behind every real job of its prio
SLEEPER = ["-I", "-S", "-c", "import time\nwhile True: time.sleep(3600)"]

_HEAVY = None


def load_heavy():
    """scripts/heavy.py as a module (cached); used for the queue-entry naming and liveness."""
    global _HEAVY
    if _HEAVY is None:
        spec = importlib.util.spec_from_file_location("heavy_under_loadtest", HERE / "heavy.py")
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        _HEAVY = mod
    return _HEAVY


# ----------------------------------------------------------------------------- waiters


def spawn_sleeper() -> subprocess.Popen:
    """A process that does nothing: the body of a synthetic waiter."""
    return subprocess.Popen([sys.executable, *SLEEPER], stdin=subprocess.DEVNULL,
                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def queue_entry(heavy, pid: int, ctime, now_ns: int, index: int, prio: int = 2) -> tuple[str, dict]:
    """(file name, record) of one synthetic queue entry, named like a broker one."""
    name = f"{heavy._prio_tag(prio)}-{now_ns + FAR_FUTURE_NS + index}-{pid}"
    rec = {"pid": pid, "ctime": ctime, "weight": 1, "prio": prio, "agent": "loadtest",
           "argv": ["loadtest-synthetic"], "synthetic": True}
    return name, rec


class SyntheticWaiters:
    """`with SyntheticWaiters(state, n) as w:` parks `n` waiters; `w.pids` are their processes.
    Leaving the block ends the processes and removes the entries."""

    def __init__(self, state: Path, n: int, spawn=spawn_sleeper, heavy=None,
                 now_ns=time.time_ns) -> None:
        self.state, self.n, self.spawn = Path(state), n, spawn
        self.heavy = heavy or load_heavy()
        self.now_ns = now_ns
        self.procs: list = []
        self.files: list[Path] = []

    @property
    def pids(self) -> list[int]:
        return [p.pid for p in self.procs]

    def __enter__(self) -> "SyntheticWaiters":
        queue = self.state / "queue"
        queue.mkdir(parents=True, exist_ok=True)
        now = self.now_ns()
        for i in range(self.n):
            proc = self.spawn()
            self.procs.append(proc)
            ident = self.heavy.proc_identity(proc.pid)
            ctime = ident[1] if ident else None
            name, rec = queue_entry(self.heavy, proc.pid, ctime, now, i)
            path = queue / name
            path.write_text(json.dumps(rec), encoding="utf-8")
            self.files.append(path)
        return self

    def __exit__(self, *exc) -> None:
        for path in self.files:
            try:
                path.unlink()
            except OSError:
                pass
        for proc in self.procs:
            try:
                proc.terminate()
            except OSError:
                pass
        for proc in self.procs:
            try:
                proc.wait(timeout=5)
            except Exception:
                pass


def live_queue_pids(state: Path) -> list[int]:
    """Pids of every `queue/` entry (synthetic or a real waiter)."""
    out = []
    try:
        names = os.listdir(Path(state) / "queue")
    except OSError:
        return out
    for n in names:
        try:
            out.append(int(json.loads((Path(state) / "queue" / n).read_text())["pid"]))
        except (OSError, ValueError, KeyError, TypeError):
            continue
    return out


# ----------------------------------------------------------------------------- sampling


def process_sample(pid: int):
    """(cpu_seconds, rss_bytes) of `pid`, or None when it is gone or unreadable."""
    try:
        import psutil  # type: ignore

        p = psutil.Process(pid)
        t = p.cpu_times()
        return t.user + t.system, p.memory_info().rss
    except ImportError:
        pass
    except Exception:
        return None
    if sys.platform.startswith("linux"):
        try:
            tck = os.sysconf("SC_CLK_TCK")
            f = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
            rss = int(Path(f"/proc/{pid}/statm").read_text().split()[1]) * os.sysconf("SC_PAGE_SIZE")
            return (int(f[11]) + int(f[12])) / tck, rss
        except (OSError, ValueError, IndexError):
            return None
    if os.name == "nt":
        return _win_sample(pid)
    return None


def _win_sample(pid: int):
    try:
        import ctypes
        from ctypes import wintypes

        k32 = ctypes.WinDLL("kernel32", use_last_error=True)
        k32.OpenProcess.restype = ctypes.c_void_p
        h = k32.OpenProcess(0x1000, False, pid)  # PROCESS_QUERY_LIMITED_INFORMATION
        if not h:
            return None
        try:
            c, e, kt, ut = (wintypes.FILETIME() for _ in range(4))
            k32.GetProcessTimes.argtypes = [ctypes.c_void_p] + [ctypes.POINTER(wintypes.FILETIME)] * 4
            if not k32.GetProcessTimes(h, ctypes.byref(c), ctypes.byref(e), ctypes.byref(kt),
                                       ctypes.byref(ut)):
                return None

            def secs(ft):
                return ((ft.dwHighDateTime << 32) | ft.dwLowDateTime) / 1e7

            class PMC(ctypes.Structure):
                _fields_ = [("cb", wintypes.DWORD), ("PageFaultCount", wintypes.DWORD)] + [
                    (n, ctypes.c_size_t) for n in (
                        "PeakWorkingSetSize", "WorkingSetSize", "QuotaPeakPagedPoolUsage",
                        "QuotaPagedPoolUsage", "QuotaPeakNonPagedPoolUsage",
                        "QuotaNonPagedPoolUsage", "PagefileUsage", "PeakPagefileUsage")]

            pmc = PMC()
            pmc.cb = ctypes.sizeof(PMC)
            k32.K32GetProcessMemoryInfo.argtypes = [ctypes.c_void_p, ctypes.POINTER(PMC),
                                                    wintypes.DWORD]
            if not k32.K32GetProcessMemoryInfo(h, ctypes.byref(pmc), pmc.cb):
                return None
            return secs(kt) + secs(ut), int(pmc.WorkingSetSize)
        finally:
            k32.CloseHandle(ctypes.c_void_p(h))
    except Exception:
        return None


def sample_waiters(pids_fn, duration_s: float, interval_s: float = 5.0, logical_cpus: int | None = None,
                   sampler=process_sample, clock=time.monotonic, sleep=time.sleep) -> dict:
    """CPU and RSS of the waiters while the queue is stable. `pids_fn()` is re-read each round.
    Returns total CPU as a percent of the whole machine (AC 4: < 0.1 % for 60 waiters), and
    RSS per waiter (max) and in total (max over the rounds), in MB."""
    cpus = logical_cpus or os.cpu_count() or 1
    t0 = clock()
    first: dict[int, float] = {}
    last: dict[int, float] = {}
    rss_max = 0.0
    rss_total_max = 0.0
    rounds = 0
    while True:
        round_rss = []
        for pid in pids_fn():
            s = sampler(pid)
            if s is None:
                continue
            cpu, rss = s
            first.setdefault(pid, cpu)
            last[pid] = cpu
            round_rss.append(rss / 1048576.0)
        if round_rss:
            rounds += 1
            rss_max = max(rss_max, max(round_rss))
            rss_total_max = max(rss_total_max, sum(round_rss))
        if clock() - t0 >= duration_s:
            break
        sleep(max(0.0, min(interval_s, duration_s - (clock() - t0))))
    elapsed = max(clock() - t0, 1e-9)
    used = sum(max(0.0, last[p] - first[p]) for p in last)
    return {"waiters": len(last), "rounds": rounds, "elapsed_s": round(elapsed, 2),
            "cpu_s": round(used, 3), "cpu_pct_of_machine": round(100.0 * used / (elapsed * cpus), 4),
            "rss_mb_max_each": round(rss_max, 1), "rss_mb_total_max": round(rss_total_max, 1),
            "logical_cpus": cpus}


# ----------------------------------------------------------------------------- jobs


def read_new_rows(log: Path, offset: int) -> tuple[list[dict], int]:
    """Rows appended to log.jsonl after byte `offset`, and the new end offset. A rotation
    (file smaller than the offset) restarts at 0."""
    try:
        size = log.stat().st_size
        if size < offset:
            offset = 0
        with open(log, "rb") as f:
            f.seek(offset)
            data = f.read()
    except OSError:
        return [], offset
    rows = []
    for line in data.decode("utf-8", "replace").splitlines():
        try:
            rows.append(json.loads(line))
        except ValueError:
            continue
    return rows, offset + len(data)


def metric_rows(rows: list[dict], worktree: str) -> list[dict]:
    """The token-holding rows of `worktree` (the job's own metric line)."""
    norm = os.path.normcase(os.path.realpath(worktree))
    return [r for r in rows if r.get("token") and "queue_depth_at_admission" in r
            and os.path.normcase(os.path.realpath(r.get("worktree", ""))) == norm]


def run_job(state: Path, worktree: str, job: list[str], timeout_s: float,
            prio: int = 1) -> dict | None:
    """Run `job` through the broker from `worktree`; its metric row, or None."""
    log = Path(state) / "log.jsonl"
    offset = log.stat().st_size if log.exists() else 0
    env = dict(os.environ, NUCLEOS_HEAVY_DIR=str(state))
    cmd = [sys.executable, str(HERE / "heavy.py"), "--prio", str(prio), "--", *job]
    subprocess.run(cmd, cwd=worktree, env=env, timeout=timeout_s, stdin=subprocess.DEVNULL,
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    rows, _ = read_new_rows(log, offset)
    mine = metric_rows(rows, worktree)
    return mine[-1] if mine else None


def _med(rows: list[dict], key: str):
    vals = [r[key] for r in rows if isinstance(r.get(key), (int, float))]
    return round(statistics.median(vals), 3) if vals else None


def summarize_phase(rows: list[dict]) -> dict:
    return {"jobs": len(rows), "run_s_median": _med(rows, "run_s"), "cpu_s_median": _med(rows, "cpu_s"),
            "held_n": sorted({r.get("held_n") for r in rows if r.get("held_n") is not None}),
            "cache": sorted({str(r.get("cache")) for r in rows}),
            "queue_depth": sorted({r.get("queue_depth_at_admission") for r in rows
                                   if r.get("queue_depth_at_admission") is not None}),
            "peak_mem_mb_median": _med(rows, "peak_mem_mb"),
            "affinity_hits": sum(1 for r in rows if r.get("affinity_hit"))}


def compare(base: dict, loaded: dict, min_jobs: int = 6, tol: float = TOLERANCE) -> dict:
    """AC 7: loaded medians within `tol` of the baseline, same held_n and cache state, K >= 6."""
    def ratio(key):
        b, l = base.get(key), loaded.get(key)
        return round(l / b, 4) if b and l is not None else None

    run_r, cpu_r = ratio("run_s_median"), ratio("cpu_s_median")
    comparable = (base["held_n"] == loaded["held_n"] and base["cache"] == loaded["cache"]
                  and min(base["jobs"], loaded["jobs"]) >= min_jobs)
    ok = (run_r is not None and run_r <= 1 + tol and cpu_r is not None and cpu_r <= 1 + tol)
    return {"run_s_ratio": run_r, "cpu_s_ratio": cpu_r, "comparable": comparable,
            "within_tolerance": ok, "pass": bool(comparable and ok)}


def run_phase(state: Path, n_waiters: int, worktrees: list[str], job: list[str], sample_s: float,
              job_timeout_s: float, interval_s: float = 5.0, spawn=spawn_sleeper,
              runner=run_job, sampler=process_sample) -> dict:
    """One phase: park the waiters, sample them, run the jobs one at a time."""
    with SyntheticWaiters(state, n_waiters, spawn=spawn) as w:
        sample = sample_waiters(lambda: live_queue_pids(state), sample_s, interval_s,
                                sampler=sampler) if n_waiters else None
        rows = []
        for wt in worktrees:
            row = runner(state, wt, job, job_timeout_s)
            if row is not None:
                rows.append(row)
    return {"waiters": n_waiters, "sample": sample, "summary": summarize_phase(rows), "rows": rows}


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    p.add_argument("--state-dir", required=True, help="broker state dir (a scratch copy)")
    p.add_argument("--waiters", default="0,60", help="comma list of waiter counts (default 0,60)")
    p.add_argument("--worktrees", required=True, help="comma list: one dedicated worktree per job")
    p.add_argument("--job", required=True, help="the command, e.g. 'cargo clippy -p core'")
    p.add_argument("--sample-s", type=float, default=120.0)
    p.add_argument("--interval-s", type=float, default=5.0)
    p.add_argument("--job-timeout-s", type=float, default=3600.0)
    p.add_argument("--out", help="write the JSON report here as well")
    return p.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    a = parse_args(argv)
    state = Path(a.state_dir)
    counts = [int(x) for x in a.waiters.split(",") if x.strip()]
    wts = [x for x in a.worktrees.split(",") if x.strip()]
    job = a.job.split()
    phases = [run_phase(state, n, wts, job, a.sample_s, a.job_timeout_s, a.interval_s)
              for n in counts]
    report = {"phases": phases}
    if len(phases) >= 2:
        report["compare"] = [compare(phases[0]["summary"], p["summary"]) for p in phases[1:]]
    text = json.dumps(report, indent=2)
    if a.out:
        Path(a.out).write_text(text, encoding="utf-8")
    print(text)
    return 0 if all(c["pass"] for c in report.get("compare", [])) else 1


if __name__ == "__main__":
    sys.exit(main())
