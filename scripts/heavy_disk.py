#!/usr/bin/env python3
"""Free-space floor for the broker's cargo target-dir pool (ticket #681).

The pool bounds the NUMBER of target dirs, not their size: a gate died with "no space left
(os error 112)" mid-build. Before cargo runs in a leased slot, `ensure_floor` reads the free
space of the pool root and, when it is below the floor, reclaims in this order, stopping as
soon as the floor is met:

1. `*/incremental` dirs of FREE slots, least recently used first;
2. the same in the slot this run leased;
3. whole FREE slot dirs, least recently used first (their registry entry is forgotten).

A slot that is busy or pinned by another live session is never touched. A slot being reclaimed
is CLAIMED with a lease record (pid = this process) under the broker mutex, deleted outside the
mutex, then released, so nobody can lease it meanwhile. Only paths under the pool slot dirs are
deleted. Everything is fail-open: an error here never stops the build; below the floor after
all of it, a warning is written and the build runs anyway.

`NUCLEOS_HEAVY_MIN_FREE_GB`: the floor in GB (default 30; 0 = off). With NUCLEOS_HEAVY_TD_ROOT
set (tests, isolated brokers) the default is 0 unless the variable is set explicitly.

This module never imports heavy.py (it may run as `__main__` or staged): the broker passes its
own functions in `h`, a mapping of the names used below (the broker's `globals()`).
"""

from __future__ import annotations

import json
import os
import shutil
import stat
import sys
import time
from pathlib import Path

DEFAULT_MIN_FREE_GB = 30.0
GB = 1024 ** 3


def min_free_gb() -> float:
    raw = os.environ.get("NUCLEOS_HEAVY_MIN_FREE_GB")
    if raw is None or not raw.strip():
        return 0.0 if os.environ.get("NUCLEOS_HEAVY_TD_ROOT") else DEFAULT_MIN_FREE_GB
    try:
        return max(0.0, float(raw))
    except ValueError:
        return DEFAULT_MIN_FREE_GB


def free_gb(path: Path) -> float:
    p = Path(path)
    while not p.exists() and p.parent != p:
        p = p.parent
    return shutil.disk_usage(p).free / GB


def _rm(path: Path) -> None:
    def onerr(func, p, _exc):
        try:
            os.chmod(p, stat.S_IWRITE)
            func(p)
        except OSError:
            pass
    shutil.rmtree(path, onerror=onerr)


def _incremental_dirs(slot: Path) -> list[Path]:
    out: list[Path] = []
    for pat in ("*/incremental", "*/*/incremental"):
        try:
            out += [d for d in slot.glob(pat) if d.is_dir() and not d.is_symlink()]
        except OSError:
            pass
    return out


def _safe_slot(path: Path, root: Path) -> bool:
    """A pool slot dir directly under the pool root: the only thing this module deletes in."""
    try:
        return (path.name.startswith(".cargo-target-pool-") and path.is_dir()
                and not path.is_symlink()
                and Path(os.path.realpath(path.parent)) == Path(os.path.realpath(root)))
    except OSError:
        return False


def _claim(directory, k, h):
    """Claim free slot k with a lease record; returns the record it replaced, or None."""
    me = os.getpid()
    with h["Mutex"](directory):
        rec = h["_read_slot"](directory, k)
        if h["_slot_busy"](rec, None):
            return None
        (directory / "target-slots").mkdir(parents=True, exist_ok=True)
        claim = dict(rec)
        claim.update(pid=me, ctime=h["proc_identity"](me)[1])
        h["_write_slot"](directory, k, claim)
        return rec


def _unclaim(directory, k, old: dict, h, emptied: bool) -> None:
    me = os.getpid()
    with h["Mutex"](directory):
        if h["_read_slot"](directory, k).get("pid") != me:
            return
        new = dict(old)
        new.update(pid=None, released=time.time())
        new.pop("ctime", None)
        if emptied:
            new["last_worktree"] = None  # the dir is gone: no warm tree to have affinity to
        h["_write_slot"](directory, k, new)


def _lru(directory, h) -> list[int]:
    def key(k):
        rec = h["_read_slot"](directory, k)
        return float(rec.get("released") or rec.get("acquired") or 0)
    return sorted(range(1, h["target_slots"]() + 1), key=key)


def ensure_floor(directory: Path, lease, h, free_fn=None, floor_gb: float | None = None,
                 headroom_gb: float | None = None) -> None:
    """Reclaim pool disk until the floor is met. Never raises. `headroom_gb` is given by a run
    with no lease (a tree target dir, which is never a slot): the target is floor + headroom."""
    try:
        floor = min_free_gb() if floor_gb is None else floor_gb
        if floor <= 0 or (not lease and headroom_gb is None):
            return
        floor += headroom_gb or 0.0
        free_fn = free_fn or free_gb
        root = h["_td_root"]()
        mine = lease[0] if lease else None
        free = free_fn(root)
        if free >= floor:
            return

        def say(what: str, before: float) -> float:
            after = free_fn(root)
            sys.stderr.write(f"heavy: disk floor {floor:g} GB: removed {what}; "
                             f"free {before:.1f} GB -> {after:.1f} GB\n")
            return after

        order = _lru(directory, h)
        # 1 + 2: incremental dirs, free slots first, then the leased one.
        for k in [k for k in order if k != mine] + ([mine] if lease else []):
            if free >= floor:
                return
            slot = h["slot_dir"](k)
            if not _safe_slot(slot, root):
                continue
            old = None
            if k != mine:
                old = _claim(directory, k, h)
                if old is None:
                    continue
            try:
                dirs = _incremental_dirs(slot)
                if dirs:
                    for d in dirs:
                        _rm(d)
                    free = say(f"{len(dirs)} incremental dir(s) of pool slot {k}", free)
            finally:
                if old is not None:
                    _unclaim(directory, k, old, h, False)
        # 3: whole free slots.
        for k in order:
            if free >= floor:
                return
            slot = h["slot_dir"](k)
            if k == mine or not _safe_slot(slot, root):
                continue
            old = _claim(directory, k, h)
            if old is None:
                continue
            try:
                h["registry_forget"](directory, h["_real"](str(slot)))
                _rm(slot)
                free = say(f"whole pool slot {k}", free)
            finally:
                _unclaim(directory, k, old, h, not slot.exists())
        if free < floor:
            sys.stderr.write(f"heavy: warning: {free:.1f} GB free is below the {floor:g} GB "
                             "floor and nothing more can be reclaimed; building anyway\n")
    except Exception as exc:
        sys.stderr.write(f"heavy: disk floor check failed (building anyway): {exc}\n")


# ---------------------------------------------------------------- disk busy / queue accounting
# The admission side (docs/disk-aware-admission.md): a measured disk signal where PDH is not
# available (Linux, /proc/diskstats) and a queue-depth rule proportional to the host. Fail-open:
# no counter, no gating.

DISKSTATS = "/proc/diskstats"
SYS_BLOCK = "/sys/block"
MIN_QUEUE_LIMIT = 8.0
_SKIP_PREFIXES = ("loop", "ram", "zram", "fd", "sr")


def queue_limit(logical: int | None = None) -> float:
    """Queue length from which one disk counts as saturated by itself: NUCLEOS_HEAVY_DISK_QUEUE_MAX
    (a number >= 0 overrides; 0 switches the rule off), else max(8, logical CPUs / 2): it grows with
    the host instead of being the constant of one machine. Busy % alone says nothing about depth on
    SSD/NVMe and virtual disks, so a deep queue gates even when busy % looks tame."""
    raw = os.environ.get("NUCLEOS_HEAVY_DISK_QUEUE_MAX", "").strip()
    if raw:
        try:
            v = float(raw)
            if v >= 0:
                return v
        except ValueError:
            pass
    n = logical if logical else (os.cpu_count() or 1)
    return max(MIN_QUEUE_LIMIT, n / 2.0)


def parse_diskstats(text: str, whole: set | None = None) -> dict:
    """{device: (io_ticks_ms, weighted_io_ms)} of the whole disks in /proc/diskstats `text`.
    `whole` is the set of whole-disk names (the entries of /sys/block); None keeps every device
    that is not loop/ram. Malformed lines are skipped."""
    out: dict = {}
    for line in text.splitlines():
        parts = line.split()
        if len(parts) < 14:
            continue
        name = parts[2]
        if name.startswith(_SKIP_PREFIXES) or (whole is not None and name not in whole):
            continue
        try:
            out[name] = (float(parts[12]), float(parts[13]))
        except ValueError:
            continue
    return out


def _read_diskstats() -> str:
    return Path(DISKSTATS).read_text(encoding="utf-8")


def linux_sample(window_s: float = 1.0, read=None, sleep=time.sleep, clock=time.monotonic,
                 whole: set | None = None) -> dict | None:
    """{"busy_pct", "queue", "disks", "ts"} from two /proc/diskstats reads `window_s` apart (busy =
    delta io_ticks / window, queue = delta weighted io time / window = average requests in
    flight), the worst whole disk winning; None when the counter is unavailable or gave no usable
    delta (never raises). `read`, `sleep`, `clock` and `whole` are injectable for tests."""
    try:
        read = read or _read_diskstats
        if whole is None:
            try:
                whole = set(os.listdir(SYS_BLOCK))
            except OSError:
                whole = None
        a = parse_diskstats(read(), whole)
        t0 = clock()
        sleep(max(0.0, window_s))
        b = parse_diskstats(read(), whole)
        dt_ms = (clock() - t0) * 1000.0
        if dt_ms <= 0:
            return None
        busy = queue = None
        names = []
        for name, (ticks1, wtd1) in b.items():
            if name not in a or ticks1 < a[name][0] or wtd1 < a[name][1]:
                continue  # new device or counter reset: no usable delta
            d_busy = max(0.0, min(100.0, 100.0 * (ticks1 - a[name][0]) / dt_ms))
            d_queue = (wtd1 - a[name][1]) / dt_ms
            busy = d_busy if busy is None else max(busy, d_busy)
            queue = d_queue if queue is None else max(queue, d_queue)
            names.append(name)
        if busy is None:
            return None
        return {"busy_pct": round(busy, 1), "queue": round(queue, 2), "disks": names,
                "ts": time.time()}
    except Exception:
        return None


def apply_queue_rule(sample, busy_gate: float, limit: float | None = None):
    """`sample` with the queue-depth rule folded into busy_pct: a disk whose queue is at or above
    the limit is saturated whatever its busy %, so busy_pct is raised to the gate (admission gates
    on busy_pct >= gate). A gate of 0 (disk gating off), a limit of 0, or a sample without a
    numeric queue is returned unchanged. Never raises; returns a new dict when it changes."""
    try:
        if not isinstance(sample, dict) or busy_gate <= 0:
            return sample
        q, busy = sample.get("queue"), sample.get("busy_pct")
        lim = queue_limit() if limit is None else limit
        if lim <= 0 or isinstance(q, bool) or not isinstance(q, (int, float)) or q < lim:
            return sample
        out = dict(sample)
        out["busy_pct"] = max(float(busy) if isinstance(busy, (int, float)) else 0.0, busy_gate)
        out["queue_saturated"] = True
        return out
    except Exception:
        return sample


def _may_write(directory) -> bool:
    """False when a newer broker version owns `directory` (heavy_broker_mark); fail-open."""
    try:
        import heavy_broker_mark

        return heavy_broker_mark.may_write(directory)
    except Exception:
        return True


def admission_sample(sample, directory=None, busy_gate: float = 90.0, now=None):
    """The disk signal admission uses, from `sample` (the PDH/fake probe result, or None).
    Without one, on Linux a /proc/diskstats sample (cached NUCLEOS_HEAVY_DISK_CACHE_S, default 3,
    in `directory/disk.json`, so waiters share it; skipped under NUCLEOS_HEAVY_FAKE_PROBE, a
    hermetic machine view). Then the queue rule. None stays None: fail open."""
    try:
        if sample is None and sys.platform.startswith("linux") \
                and not os.environ.get("NUCLEOS_HEAVY_FAKE_PROBE"):
            t = time.time() if now is None else now
            cache = Path(directory) / "disk.json" if directory else None
            if cache is not None:
                try:
                    c = json.loads(cache.read_text(encoding="utf-8"))
                    ttl = float(os.environ.get("NUCLEOS_HEAVY_DISK_CACHE_S", "") or 3.0)
                    if isinstance(c, dict) and 0 <= t - float(c.get("ts")) < ttl:
                        sample = c
                except Exception:
                    pass
            if sample is None:
                try:
                    window = float(os.environ.get("NUCLEOS_HEAVY_DISK_WINDOW_S", "") or 1.0)
                except ValueError:
                    window = 1.0
                sample = linux_sample(window)
                if sample is not None and cache is not None and _may_write(directory):
                    try:
                        tmp = cache.with_name(f"disk.json.{os.getpid()}.tmp")
                        tmp.write_text(json.dumps(sample), encoding="utf-8")
                        os.replace(tmp, cache)
                    except Exception:
                        pass
        return apply_queue_rule(sample, busy_gate)
    except Exception:
        return sample
