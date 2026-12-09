#!/usr/bin/env python3
"""Fast lane for short broker jobs (spec 2026-12-06-broker-espera-agnostica, section 3.6).

Pure and import-safe: no I/O, no side effects at import, nothing here touches the broker state.
It answers four questions for the broker: which history a request belongs to (`shape_key`), how long
it will run (`predict_run_s`), whether that is short enough for the lane (`is_fast`), and whether the
lane may start one more job (`fast_slot_admissible`). `order_queue` places a fast entry ahead of
queued long ones only. The lane never raises the ceiling of 6: its single job runs beyond it.
"""

from __future__ import annotations

import math
import os

try:  # same p90 as the cost model; a standalone copy keeps this module usable on its own
    from heavy_cost import _p90
except Exception:  # pragma: no cover
    def _p90(values):
        s = sorted(values)
        return s[max(0, math.ceil(0.9 * len(s)) - 1)]

FAST_S_DEFAULT = 60.0
N_MIN = 3
N_LAST = 10
MAX_FAST_RUNNING = 1
CEILING = 6  # documented only: the lane never counts toward it and nothing here raises it
GATING_DEFAULT = 90.0  # same default as NUCLEOS_HEAVY_DISK_BUSY_PCT

_PKG_FLAGS = ("-p", "--package")
_VALUE_FLAGS = ("--manifest-path", "--target", "--features", "-F", "--profile", "--target-dir",
                "-j", "--jobs", "--prefix", "-C", "--message-format", "--color")


def _norm_path(w) -> str:
    return str(w).replace("\\", "/").rstrip("/") or "-"


def split_argv(argv) -> tuple[str, str, tuple[str, ...]]:
    """(subcommand, package, filters) of a command: filters are the sorted positional words after
    the subcommand and the passthrough words after `--`; flags and their values are dropped
    except `-p/--package`, which is the package."""
    if isinstance(argv, str):
        argv = argv.split()
    words = [str(a) for a in (argv or [])][1:]
    pos: list[str] = []
    pkgs: list[str] = []
    after = False
    i = 0
    while i < len(words):
        a = words[i]
        if after:
            pos.append(a)
        elif a == "--":
            after = True
        elif a in _PKG_FLAGS:
            if i + 1 < len(words):
                pkgs.append(words[i + 1])
            i += 1
        elif a.startswith("--package="):
            pkgs.append(a.split("=", 1)[1])
        elif a in _VALUE_FLAGS:
            i += 1
        elif a.startswith("-") and a != "-":
            pass
        elif a.startswith("+") and not pos:
            pass
        else:
            pos.append(a)
        i += 1
    sub = pos[0] if pos else "-"
    return sub, "+".join(sorted(pkgs)) or "-", tuple(sorted(_norm_path(w) for w in pos[1:]))


def shape_key(kind, argv, worktree, package: str | None = None) -> str:
    """Command-shape key: kind + normalized filters, then worktree and package."""
    sub, pkg, filters = split_argv(argv)
    wt = os.path.normcase(_norm_path(worktree or "-"))
    return "|".join((str(kind or "-"), sub, ",".join(filters) or "-", wt, package or pkg))


def row_key(row: dict) -> str:
    """The key of one `log.jsonl` row (fields `kind`, `argv`, `worktree`)."""
    return shape_key(row.get("kind"), row.get("argv"), row.get("worktree"))


def predict_run_s(log_rows, key: str, n_min: int = N_MIN, n_last: int = N_LAST) -> float | None:
    """p90 of the last `n_last` (>= n_min) `run_s` > 0 samples of `key`, in log order; None when
    fewer than `n_min` samples exist."""
    n_min = max(1, int(n_min))
    samples: list[float] = []
    for r in log_rows or ():
        try:
            v = float(r.get("run_s") or 0)
            if v > 0 and row_key(r) == key:
                samples.append(v)
        except Exception:
            continue
    samples = samples[-max(n_min, int(n_last)):]
    if len(samples) < n_min:
        return None
    return round(_p90(samples), 3)


def fast_threshold_s() -> float:
    """NUCLEOS_HEAVY_FAST_S, default 60; garbage or a non-positive value takes the default."""
    try:
        v = float(os.environ.get("NUCLEOS_HEAVY_FAST_S", ""))
    except ValueError:
        return FAST_S_DEFAULT
    return v if v > 0 else FAST_S_DEFAULT


def is_fast(pred, threshold: float | None = None) -> bool:
    """True when the prediction is known and below the threshold. No history -> normal lane."""
    if pred is None:
        return False
    th = fast_threshold_s() if threshold is None else float(threshold)
    return float(pred) < th


def fast_slot_admissible(disk_busy, gating_threshold: float = GATING_DEFAULT, fast_running: int = 0) -> bool:
    """May one more fast job start beyond the regular ones? At most one fast job runs, and only
    while the measured disk busy % is below the gating threshold. An unknown disk busy (None)
    refuses: the lane never adds saturation it cannot see. A threshold of 0 (gate off in the
    broker) is not honoured here: the lane then stays closed."""
    if int(fast_running or 0) >= MAX_FAST_RUNNING:
        return False
    if disk_busy is None or gating_threshold is None or float(gating_threshold) <= 0:
        return False
    return float(disk_busy) < float(gating_threshold)


def order_queue(queue: list, is_fast_fn) -> list:
    """Order of the *queued* entries (running jobs are not in `queue` and are never touched):
    fast entries first, then the long ones, each group keeping its incoming order (FIFO,
    priority and aging are already applied by the caller). Pure: returns a new list."""
    fast = [e for e in queue if is_fast_fn(e)]
    slow = [e for e in queue if not is_fast_fn(e)]
    return fast + slow
