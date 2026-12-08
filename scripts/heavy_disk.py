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


def ensure_floor(directory: Path, lease, h, free_fn=None, floor_gb: float | None = None) -> None:
    """Reclaim pool disk until the floor is met. Never raises."""
    try:
        floor = min_free_gb() if floor_gb is None else floor_gb
        if floor <= 0 or not lease:
            return
        free_fn = free_fn or free_gb
        root = h["_td_root"]()
        mine = lease[0]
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
        for k in [k for k in order if k != mine] + [mine]:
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
