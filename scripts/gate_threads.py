#!/usr/bin/env python3
"""`--test-threads` for the nextest steps of scripts/gates.sh.

A test process is mostly waiting (processes, git, disk), so one thread per core of the suite's share
(cpus // cap) leaves the machine idle. The broker log says what a busy slot really costs:

    cores per slot = cpu_s / (test_s * threads)        (median over recent full runs)
    threads        = floor(cpus / (suite_cap * cores per slot))

so the `suite_cap` suites the broker admits together add up to the machine. Bounds: at most the
ceiling, at most what the RAM above the broker's free-RAM floor holds, at least 2. With too little
usable history the answer is cpus // cap. An explicit NUCLEOS_GATE_TEST_THREADS or
NEXTEST_TEST_THREADS wins, except a NEXTEST_TEST_THREADS equal to NUCLEOS_HEAVY_CPU_SHARE, which is
heavy.py's own guess for its suite children and not an owner's choice.

Settings (env first, then the key in the broker's config.json):

    NUCLEOS_GATE_THREADS_WINDOW / gate_threads_window              (20)
        Newest usable runs read. Same window as heavy_cost.build_costs: old code stops counting.
    NUCLEOS_GATE_THREADS_MIN_SAMPLES / gate_threads_min_samples    (3)
        Fewer usable runs than this is no history. Same minimum as heavy_cost.build_costs.
    NUCLEOS_GATE_THREADS_MAX / gate_threads_max                    (logical CPUs)
        Ceiling. The default is nextest's own default, the most measured here (32 on 32 CPUs).
    NUCLEOS_GATE_THREADS_MAX_BUILD_S / gate_threads_max_build_s    (10)
        cpu_s and peak_mem_mb cover the whole command, so a run counts only if it built for at
        most this long. No-build runs take 2-8 s to reach the first test; a real build takes minutes.
    NUCLEOS_GATE_THREADS_TAIL_BYTES / gate_threads_tail_bytes      (4000000)
        Bytes read from the end of each log file. Same as heavy_cost.rebuild_costs.

CLI: stdout is the number (nothing, exit 0, when it cannot decide; gates.sh treats empty as "no
flag"); stderr gets one line saying how it was chosen.
"""

import json
import os
import statistics
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

FLOOR = 2
DEFAULTS = {"window": 20, "min_samples": 3, "max": None, "max_build_s": 10, "tail_bytes": 4_000_000}
# heavy.py rotates log.jsonl to log.jsonl.1; right after a rotation the history is in the latter.
LOG_NAMES = ("log.jsonl.1", "log.jsonl")
# nextest: 0 = all passed, 100 = some test failed. Anything else did not run the suite.
RAN_EXITS = (0, 100)


def _positive(value):
    try:
        n = int(str(value).strip())
    except (TypeError, ValueError):
        return None
    return n if n > 0 else None


def _num(v):
    return isinstance(v, (int, float)) and not isinstance(v, bool)


def override(env):
    """The owner's explicit thread count, or None."""
    n = _positive(env.get("NUCLEOS_GATE_TEST_THREADS"))
    if n:
        return n
    n = _positive(env.get("NEXTEST_TEST_THREADS"))
    if n and n != _positive(env.get("NUCLEOS_HEAVY_CPU_SHARE")):
        return n
    return None


def row_threads(row, logical):
    """Test threads a logged run used: the argv flag (`-j` is nextest's alias), else the broker's
    cpu_share, else every logical CPU. None when the row does not say."""
    argv = row.get("argv")
    if not isinstance(argv, list) or not argv:
        return None
    args = [str(a) for a in argv]
    for i, a in enumerate(args):
        if a == "--":
            break
        if a in ("--test-threads", "-j", "--jobs"):
            return _positive(args[i + 1]) if i + 1 < len(args) else None
        if a.startswith(("--test-threads=", "--jobs=")):
            return _positive(a.split("=", 1)[1])
    share = row.get("cpu_share")
    if share is not None:
        return _positive(share)
    return _positive(logical)


def row_sample(row, logical, max_build_s):
    """(cores per busy slot, peak MB per thread or None) of one log row; None when the row is not
    a complete, unfiltered nextest suite that did not build meaningfully."""
    try:
        import heavy_cost
        cls = str(row["cls"])
        if not heavy_cost.is_suite_class(cls) or cls.split("|")[1] != "nextest":
            return None
        if any(str(a).startswith(("-E", "--filterset", "--filter-expr")) for a in row["argv"]):
            return None
        if row["exit"] not in RAN_EXITS or row["tests_done"] < row["tests_total"]:
            return None  # stopped early: the wall time is not a suite's
        if any(row.get(k) for k in ("suspended_s", "stalled", "preempted", "reason")):
            return None  # the wall time includes time the tests were not running
        build_s, test_s, cpu_s = row["build_s"], row["test_s"], row["cpu_s"]
        if not (_num(build_s) and _num(test_s) and _num(cpu_s)):
            return None
        n = row_threads(row, logical)
        if n is None or build_s > max_build_s or test_s <= 0 or cpu_s <= 0:
            return None
        mem = row.get("peak_mem_mb")
        return cpu_s / (test_s * n), mem / n if _num(mem) and mem > 0 else None
    except Exception:
        return None


def history(rows, logical, max_build_s, window):
    """The samples of the newest `window` usable rows (`rows` oldest first)."""
    found = [s for s in (row_sample(r, logical, max_build_s) for r in rows) if s]
    return found[-window:]


def size(cpus, cap, samples=(), min_samples=1, ceiling=None, total_mb=None, floor_mb=None):
    """(threads, cores per slot or None, samples used). `floor_mb` is the free RAM the broker
    keeps; the other `total_mb` is split between `cap` suites."""
    cpus = _positive(cpus) or FLOOR
    cap = _positive(cap) or 1  # 0 = cap off, junk: a suite may have the whole machine
    if not samples or len(samples) < min_samples:
        return max(FLOOR, cpus // cap), None, len(samples)
    cores = statistics.median(c for c, _ in samples)
    n = min(int(cpus / (cap * cores)), _positive(ceiling) or cpus)
    per_thread = max((m for _, m in samples if m), default=None)  # worst seen: it is a guard
    if per_thread and _num(total_mb) and _num(floor_mb):
        n = min(n, int((total_mb - floor_mb) / (cap * per_thread)))
    return max(FLOOR, n), cores, len(samples)


def threads(cpus, cap, env=None, **measured):
    env = os.environ if env is None else env
    return override(env) or size(cpus, cap, **measured)[0]


def setting(name, env, config):
    for value in (env.get("NUCLEOS_GATE_THREADS_" + name.upper()),
                  config.get("gate_threads_" + name)):
        n = _positive(value)
        if n:
            return n
    return DEFAULTS[name]


def read_rows(directory, tail_bytes):
    """The log rows in the last `tail_bytes` of each log file, oldest first; junk is skipped."""
    rows = []
    for name in LOG_NAMES:
        try:
            with open(Path(directory) / name, "rb") as fh:
                end = fh.seek(0, os.SEEK_END)
                fh.seek(max(0, end - tail_bytes))
                lines = fh.read().decode("utf-8", errors="replace").splitlines()
        except OSError:
            continue
        if end > tail_bytes:
            lines = lines[1:]  # cut mid-row
        for line in lines:
            try:
                row = json.loads(line)
            except (ValueError, RecursionError):
                continue
            if isinstance(row, dict):
                rows.append(row)
    return rows


def broker_cap():
    """The broker's suite cap, read-only; None when it cannot be resolved."""
    try:
        import heavy_cost
        return heavy_cost.suite_cap()
    except Exception:
        return None


def measured(env, cpus):
    """The keyword arguments of `size` from the broker's log, config and probe; {} on any error."""
    try:
        import heavy_cost
        config = heavy_cost.read_config()
        rows = read_rows(heavy_cost.heavy_state_dir(), setting("tail_bytes", env, config))
        found = {
            "samples": history(rows, cpus, setting("max_build_s", env, config),
                               setting("window", env, config)),
            "min_samples": setting("min_samples", env, config),
            "ceiling": setting("max", env, config),
        }
    except Exception:
        return {}
    try:
        probe = heavy_cost.probe()
        found.update(total_mb=probe["total_mb"], floor_mb=heavy_cost.min_avail_mb(probe))
    except Exception:
        pass  # no probe: no memory guard
    return found


def main():
    try:
        n = override(os.environ)
        if n:
            why = "owner override"
        else:
            cpus, cap = os.cpu_count(), broker_cap()
            n, cores, count = size(cpus, cap, **measured(os.environ, cpus))
            if cores is None:
                why = f"cpus {cpus} // suite cap {cap}; {count} usable runs in the log"
            else:
                why = f"{cores:.3f} cores per busy slot over {count} runs, suite cap {cap}"
        print(n)
        print(f"gate_threads: --test-threads {n} ({why})", file=sys.stderr)
    except Exception:
        pass
    return 0


if __name__ == "__main__":
    sys.exit(main())
