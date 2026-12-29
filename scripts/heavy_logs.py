#!/usr/bin/env python3
"""Log hygiene and per-job metric line for the heavy broker (scripts/heavy.py).

Standard library only and fail-open: nothing here may raise into the broker.

- `append_rotating`: one whole-line append to a jsonl log, rotating by size first. Over the cap
  (default 8 MiB) the file is renamed to `.1`, older generations shift up and only `keep` (3)
  survive. Rotation is serialised with a mkdir lock and re-checked under it, so two brokers that
  see the same oversize file rotate it once. A writer that opened the file before the rename
  still appends to the renamed file: no line is lost.
- `SlowSampler`: 1-in-N sampling of `slow` Mutex events per reason, so the log does not feed the
  convoy it measures. The first event of each reason in a process is always kept.
- `complete_metric`: the fields spec 2026-12-06 (3.5) wants on every token-holding job's row of
  `log.jsonl`, and `validate_metric` for the schema test.
"""

from __future__ import annotations

import os
import time
from pathlib import Path

DEFAULT_MAX_BYTES = 8 * 1024 * 1024
KEEP = 3
LOCK_STALE_S = 10.0
SLOW_SAMPLE_N = 10


def _env_num(name: str, default: float) -> float:
    try:
        v = float(os.environ.get(name, ""))
        return v if v > 0 else default
    except ValueError:
        return default


def max_bytes(*env_names: str) -> int:
    """Size cap: the first of `env_names` that is a positive number, else NUCLEOS_HEAVY_LOG_MAX_BYTES,
    else 8 MiB."""
    for name in (*env_names, "NUCLEOS_HEAVY_LOG_MAX_BYTES"):
        try:
            v = float(os.environ.get(name, ""))
            if v > 0:
                return int(v)
        except ValueError:
            continue
    return DEFAULT_MAX_BYTES


def _gen(path: Path, n: int) -> str:
    return f"{path}.{n}"


def rotate_if_needed(path: Path, cap: int | None = None, keep: int = KEEP) -> bool:
    """Rotate `path` when it is at or over `cap` bytes. True when this call rotated. Never raises."""
    path = Path(path)
    cap = max_bytes() if cap is None else cap
    try:
        if path.stat().st_size < cap:
            return False
    except OSError:
        return False
    lock = Path(str(path) + ".rot")
    try:
        lock.mkdir()
    except OSError:
        try:  # a rotator that died mid-way must not stop rotation for good
            if time.time() - lock.stat().st_mtime > LOCK_STALE_S:
                lock.rmdir()
        except OSError:
            pass
        return False  # somebody else is rotating: our append goes to whichever file is current
    try:
        try:
            if path.stat().st_size < cap:  # re-check: the winner before us already rotated
                return False
        except OSError:
            return False
        for n in range(keep - 1, 0, -1):  # .2 -> .3, .1 -> .2 (the oldest is overwritten)
            try:
                os.replace(_gen(path, n), _gen(path, n + 1))
            except OSError:
                pass
        os.replace(str(path), _gen(path, 1))
        return True
    except OSError:
        return False
    finally:
        try:
            lock.rmdir()
        except OSError:
            pass


def _append_whole_nt(path: Path, data: bytes) -> bool:
    """Windows has no atomic O_APPEND (the CRT seeks, then writes, so two writers overwrite each
    other). A handle with FILE_APPEND_DATA only is positioned at the end by the kernel on every
    write. False on any failure, and the caller falls back to os.write."""
    try:
        import ctypes
        from ctypes import wintypes

        k32 = ctypes.WinDLL("kernel32", use_last_error=True)
        k32.CreateFileW.argtypes = [
            wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, ctypes.c_void_p,
            wintypes.DWORD, wintypes.DWORD, ctypes.c_void_p]
        k32.CreateFileW.restype = ctypes.c_void_p
        k32.WriteFile.argtypes = [
            ctypes.c_void_p, ctypes.c_char_p, wintypes.DWORD,
            ctypes.POINTER(wintypes.DWORD), ctypes.c_void_p]
        k32.WriteFile.restype = wintypes.BOOL
        k32.CloseHandle.argtypes = [ctypes.c_void_p]
        k32.CloseHandle.restype = wintypes.BOOL
        # FILE_APPEND_DATA, share read|write|delete, OPEN_ALWAYS, FILE_ATTRIBUTE_NORMAL
        h = k32.CreateFileW(str(path), 0x4, 0x7, None, 4, 0x80, None)
        if h is None or h == ctypes.c_void_p(-1).value:
            return False
        try:
            written = wintypes.DWORD(0)
            return bool(k32.WriteFile(h, data, len(data), ctypes.byref(written), None))
        finally:
            k32.CloseHandle(h)
    except Exception:
        return False


def _plain_append(path: Path, data: bytes) -> None:
    if os.name == "nt" and _append_whole_nt(path, data):
        return
    fd = os.open(str(path), os.O_WRONLY | os.O_APPEND | os.O_CREAT | getattr(os, "O_BINARY", 0),
                 0o666)
    try:
        os.write(fd, data)
    finally:
        os.close(fd)


def append_rotating(path: Path, data: bytes, writer=None, cap: int | None = None,
                    keep: int = KEEP) -> None:
    """Rotate if oversize, then append `data` (whole lines) in one write. `writer(path, data)`
    may return False to fall back to the default append. Raises only the write's own error."""
    path = Path(path)
    rotate_if_needed(path, cap, keep)
    if writer is not None and writer(path, data):
        return
    _plain_append(path, data)


class SlowSampler:
    """`keep(reason)`: True for the 1st, (N+1)th, ... event of each reason. N from
    NUCLEOS_HEAVY_SLOW_SAMPLE (1 keeps everything)."""

    def __init__(self, n: int | None = None) -> None:
        self.n = max(1, int(_env_num("NUCLEOS_HEAVY_SLOW_SAMPLE", SLOW_SAMPLE_N))
                     if n is None else int(n))
        self.seen: dict[str, int] = {}

    def keep(self, reason: str) -> bool:
        c = self.seen.get(reason, 0)
        self.seen[reason] = c + 1
        return c % self.n == 0


# --------------------------------------------------------------------------- job metric line

METRIC_FIELDS = ("queue_depth_at_admission", "held_n", "cache", "slot", "affinity_hit",
                 "wait_token_s", "run_s", "cpu_s", "peak_mem_mb")
CACHE_VALUES = ("hit", "miss_none", "miss_src", "miss_toolchain", "miss_env",
                "skip_failfirst", "skip_forced", "skip_full", "uncacheable")


def derive_cache(row: dict, affinity_hit: bool | None) -> str:
    """A cache state for a row the result cache did not classify: a registry hit that compiled
    nothing is `hit`; a pool run that did not get its own slot back rebuilds (`miss_src`)."""
    if row.get("fp_hit") and not row.get("compiled"):
        return "hit"
    if affinity_hit is False:
        return "miss_src"
    return "miss_none"


def complete_metric(row: dict, ctx: dict) -> dict:
    """Set the metric fields on `row` (an existing value wins). `ctx` carries what only the
    admission knows: queue_depth, held_n, slot, affinity_hit. Missing values become None."""
    row.setdefault("queue_depth_at_admission", ctx.get("queue_depth"))
    row.setdefault("held_n", ctx.get("held_n"))
    row.setdefault("slot", ctx.get("slot"))
    row.setdefault("affinity_hit", ctx.get("affinity_hit"))
    if not row.get("cache"):  # the result cache's own outcome (hit, miss_*, skip_*) always wins
        row["cache"] = derive_cache(row, ctx.get("affinity_hit"))
    for k in ("wait_token_s", "run_s", "cpu_s", "peak_mem_mb"):
        row.setdefault(k, None)
    return row


def validate_metric(row: dict) -> list[str]:
    """Problems with the metric fields of `row` (empty when the schema holds)."""
    bad = [f"missing {k}" for k in METRIC_FIELDS if k not in row]
    def num(k, allow_none):
        v = row.get(k)
        ok = (v is None and allow_none) or (
            isinstance(v, (int, float)) and not isinstance(v, bool) and v >= 0)
        if k in row and not ok:
            bad.append(f"{k} must be a non-negative number" + (" or null" if allow_none else ""))
    for k in ("queue_depth_at_admission", "held_n", "wait_token_s", "run_s"):
        num(k, k in ("queue_depth_at_admission", "held_n"))
    for k in ("cpu_s", "peak_mem_mb"):
        num(k, True)
    if "cache" in row and row["cache"] not in CACHE_VALUES:
        bad.append(f"cache must be one of {CACHE_VALUES}")
    if "slot" in row and not (row["slot"] is None or isinstance(row["slot"], int)):
        bad.append("slot must be an int or null")
    if "affinity_hit" in row and not (row["affinity_hit"] is None
                                      or isinstance(row["affinity_hit"], bool)):
        bad.append("affinity_hit must be a bool or null")
    return bad
