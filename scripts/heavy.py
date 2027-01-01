#!/usr/bin/env python3
"""Heavy-command broker: runs one build/test command under a per-machine admission
scheme and appends one telemetry line per run.

    heavy.py [--prio -1|0|1|2] [--agent ID] [--kind auto|cargo|node|go] [--wait-max S] [--] argv...
    heavy.py status
    heavy.py report [--since YYYY-MM-DD]
    heavy.py hold-worktree [--prio N] [--] argv...
    heavy.py warm [--cwd PATH] [-- argv...]

Waiting has no deadline: a request waits until it is admitted, silently except for one stderr line
when it enters the queue and one when it is admitted (`status` shows each waiter's position and
reason). Only `--wait-max S` or NUCLEOS_HEAVY_WAIT_MAX sets a deadline, and only then can a wait
end in exit 75 (queue timeout) or give up early on a worktree a gate holds. Exit 69: the broker is
dead (its mutex stayed unreachable for NUCLEOS_HEAVY_BROKER_DEAD_S, default 300); nothing ran.

Admission is a machine token queue: every request has a weight (heavy_classify) and a
priority; the head of the queue (priority, then arrival) is admitted by the admission mode
(`NUCLEOS_HEAVY_ADMISSION`): `dynamic` (default) while fewer than NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS (default 12; ceiling also limited by RAM: total/6 GB, floor 4) jobs are held
and the live probe shows room (free RAM, default min(6 GB, a quarter of total), idle cores, and
a settle window since the last admission when that room is close to the floors),
or nothing is held; and at most NUCLEOS_HEAVY_SUITE_CAP (default 3, 0 = off, never above the
held-jobs ceiling) full test suites (unfiltered `cargo nextest`/`cargo test` over several crates
or the workspace) are held, counted for their whole run, test phase included (rule `suite_cap`,
shown on the queued line and in `status`): they are process/git/disk bound, so the idle-CPU
probe cannot see them; an unreadable probe falls back to `static`, the held weights plus its own
fitting the capacity (`NUCLEOS_HEAVY_CAPACITY`, default 4; setting it forces `static`);
`shadow` decides as static and only logs the cost model's opinion. Underneath it sits the
runtime: process liveness (pid + creation time), the directory mutex, running the child
inside a Windows Job object (so a hard-killed broker takes its child with it),
`NUCLEOS_HEAVY=0`, and fail-open. A bug in the broker must run the command, never block it;
a busy mutex is contention, not a bug: it is waited out (exit 75 under a deadline, else 69).
Exit 76: the command's process tree used no CPU for NUCLEOS_HEAVY_STALL_SECS (default 600, 0 = off),
so it deadlocked or waited on something and was killed: do not re-run it blindly, read the thread
dump named on stderr.
Per-kind cap: at most NUCLEOS_HEAVY_CAP_MAX (default 2, 0 = off) concurrent brokers whose
`--agent` starts with NUCLEOS_HEAVY_CAP_PREFIX (default `leaf-`, empty = off) are in flight at
once, so leaf self-checks never take every target slot and one stays free for the gate. A capped
request waits for a place BEFORE it queues for a token (so it cannot block the queue head), and
under a deadline exits 75 like any queue timeout. Places are `cap/<pid>` records in
the state dir, reaped when their owner dies; fail-open. Nested calls take no second place.
Disk pressure (dynamic mode only, Windows only via PDH; elsewhere there is no signal and no
gating): while something is held and a physical disk of the target dir or cwd is at least
NUCLEOS_HEAVY_DISK_BUSY_PCT busy (default 90, 0 = off), the head of the queue waits (rule
`disk`, shown on the queued line and as `disk:` in `status`). Optionally also needs a queue
length of NUCLEOS_HEAVY_DISK_QUEUE (default off). A sample takes NUCLEOS_HEAVY_DISK_WINDOW_S
(default 1.0) and is cached NUCLEOS_HEAVY_DISK_CACHE_S (default 3) in `disk.json`. The head is
still admitted when nothing is held; the light lane is not gated. NUCLEOS_HEAVY_FAKE_DISK is a
JSON test hook (e.g. {"busy_pct": 97}). Each run's telemetry also records `write_mb`.

Start marker: the verify executor sets NUCLEOS_START_MARKER (a base path) and NUCLEOS_START_GUARD
for a unit it runs behind this broker. Each real command (never `hold-worktree`) writes
`<base>.seen` when it enters the queue and `<base>.started` when it is admitted, just before it
spawns the command; `.started` is then followed by a wait for the guard file to be gone (the
executor's warm sweep raises it while it decides about, and removes, the unit's warm dir). Until
`.started` exists the executor may remove that dir, since nothing of this unit uses it yet. Both
steps are fail-open: without the variables, or when a file cannot be written, the command runs as
it always did. See `mark_seen` and `mark_started`.

VIP lane: priority -1 (`--prio -1` or NUCLEOS_HEAVY_PRIO=-1) orders before every other request and
is never overtaken (aging only lifts down to 0). Its queue file is named `v-<epoch_ns>-<pid>`. At
the head it gets ONE reserved slot above the ceiling (NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS + 1, never
more) and ignores the suite cap and the disk-busy rule; the RAM, idle-core and settle checks still
apply, so a VIP never starves the machine. `status` marks its entries `VIP`.

Gate reserve: with NUCLEOS_HEAVY_PROJECT and NUCLEOS_HEAVY_RESERVE=N (the daemon sets both on the
brokered units of a project that reserves gate units), a project holding fewer than N jobs has its
first N - held waiters ordered ahead of everything but the VIP lane. Admission limits still apply.

Auto capacity limits (spec 2026-11-28-limites-auto-capacidade-design; logic in heavy_cost.py
`auto_*`, shared with the Rust daemon through core/tests/vectors/capacity_auto.json). suite_cap,
max_jobs, TARGET_SLOTS and CAP_MAX each have a mode, `fixed` (default, behaviour unchanged) or
`auto`: config.json `<name>_mode` (suite_cap_mode, max_jobs_mode, target_slots_mode,
cap_max_mode) or env NUCLEOS_HEAVY_<NAME>_MODE. In auto the configured number is the floor and
the value floats up to a hardware ceiling H following the live slack f. Any failure gives `fixed`.
`<state dir>/headroom.json`, written atomically (tmp + replace) on each dynamic admission sample
(at most 1/s per process) and by `heavy.py probe` (one-shot, fail-open, always exit 0):
  {"v": 1, "ts": <epoch s>, "ram_avail_gb", "ram_total_gb", "logical", "idle_cores",
   "disk_busy_pct", "disk_queue", "write_mb" (the last three null when unknown),
   "f": <slack 0..1>, "auto": {<number>: {"H", "f", "fixed", "last_change", "reason"}},
   "ceiling_suite_cap", "ceiling_max_jobs", "ceiling_target_slots": <int>}
`ceiling_*` is the controller's current value (>= fixed). A reader treats the file as unreadable,
and every number as `fixed`, when it is absent, corrupt, lacks a numeric `ts`, or `ts` is older
than 30 s. The controller state lives next to it in `auto.json` (broker-owned).

NUCLEOS_HEAVY_MIN_FREE_GB (default 30, 0 = off; default 0 when NUCLEOS_HEAVY_TD_ROOT is set):
free-space floor of the target-dir pool. Before cargo runs in a leased slot, below the floor the
broker reclaims incremental dirs, then whole free slots (see heavy_disk.py), and builds anyway.

Light lane: while the budget is full, a class that light.json (heavy_cost.build_light) learned as
small starts without a token, as `light/<pid>`, at most NUCLEOS_HEAVY_LIGHT_MAX (default 2) at
once, if the live probe has room for it (`light_fits`). Cargo never takes it, except `cargo fmt`
(static entry); warm runs never do. `go test`/`go vet` and `npx`/`npm exec` vitest/tsc that have
no qualifying learned entry use a static one (heavy_cost.tool_light_entry); those records carry
`"tool": true` and count only against their own cap, NUCLEOS_HEAVY_LIGHT_TOOL_MAX (default 2), so
they never take the places python/fmt steps use.

Standard library only. Never `os.kill(pid, 0)` on Windows: CPython maps it to
TerminateProcess.
"""

from __future__ import annotations

import collections
import hashlib
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import stat
import statistics
import tempfile
import threading
import time
from pathlib import Path
from typing import Callable

LOG_VERSION = 1
# A log line names the command, clipped: enough to tell a filtered test from a full suite,
# never a megabyte of generated arguments.
LOG_ARGV_WORDS = 40
LOG_ARGV_CHARS = 300
MUTEX_STALE_S = 60.0
MUTEX_WAIT_S = 30.0
MUTEX_POLL_S = 0.05
# Measurement (2026-10-22, mutex.jsonl): four calls timed out together with n_exists=1 and
# owner_held_s 0.1 -- the machine froze ~37 s inside one poll. A deadline alone cannot tell a
# stall from contention, so a timeout also needs this many failed attempts (half the nominal
# polls), and MUTEX_WAIT_CAP_X times the timeout is the wall-clock cap that raises regardless.
MUTEX_MIN_ATTEMPTS_FRAC = 0.5
MUTEX_WAIT_CAP_X = 4.0
# Measurement (2026-10-07, "broker mutex busy" fail-opens): an acquisition that waits or
# holds longer than this, and every timeout, gets a row in `mutex.jsonl`.
MUTEX_TRACE_S = 1.0
# A lock dir younger than this is never reclaimable (the ownerless fallback needs > 5 s and a
# live-owner check needs a dead owner), so _stale() answers without opening `owner`: on Windows
# that open lacks FILE_SHARE_DELETE and stalls the holder's unlink (~1 s of retries) once per poll.
MUTEX_FRESH_S = 1.0
STILL_ACTIVE = 259
DEFAULT_CAPACITY = 4
# Predicted peak memory (p90 of the class, costs.json) from which a request weighs
# capacity - 1. Off unless NUCLEOS_HEAVY_BIG_MEM_MB sets it. Measured 2026-10-27 (log.jsonl): with
# it on at 5120, every nucleos-core run weighed 3 and ran alone, yet ran no faster (run p50
# 415 s vs 230-490 s two-to-four abreast on 10-15..10-20) while its wait p50 went 0 s -> 1865 s.
BIG_MEM_MB = float("inf")
AGENT_WAIT_MAX_S = 540.0
CALLER_WAIT_MAX_S = 3600.0
EXIT_QUEUE_TIMEOUT = 75  # only a caller that set --wait-max / NUCLEOS_HEAVY_WAIT_MAX queue-times out
EXIT_BROKER_DEAD = 69  # sysexits EX_UNAVAILABLE: an open-ended wait on a broker that stopped answering
# How long the broker mutex may stay unreachable before a waiter with no deadline calls the broker
# dead (NUCLEOS_HEAVY_BROKER_DEAD_S overrides it). A live holder keeps it for milliseconds.
DEFAULT_BROKER_DEAD_S = 300.0
EXIT_STALLED = 76
EXIT_SPAWN_FAILED = 71  # sysexits EX_OSERR; core/src/verify/exec.rs reads it
SPAWN_FAILED_MARKER = "heavy: spawn failed: "
DEFAULT_STALL_S = 600.0
# Seconds kept between heavy.py's own wait cap and the Bash tool's default timeout (see wait_max_s).
BASH_MARGIN_S = 30.0
# Per-kind cap: at most DEFAULT_CAP_MAX brokers whose --agent starts with DEFAULT_CAP_PREFIX in
# flight at once (leaf self-checks), so one target slot stays free for the gate.
DEFAULT_CAP_PREFIX = "leaf-"
DEFAULT_CAP_MAX = 2
# The stall watcher's thread dump: this machine's gdb goes first (NUCLEOS_HEAVY_GDB overrides it),
# deepest processes first, because the stuck one is a test binary under cargo, never cargo.
GDB_FIXED_PATH = r"C:\Projects\mingw64\bin\gdb.exe"
GDB_DEFAULT_TIMEOUT_S = 120.0
GDB_MAX_PROCESSES = 6

SUBCOMMANDS = ("status", "report", "hold-worktree", "warm", "idle", "gc", "config", "probe")
SWEEP_EVERY_S = 3600.0
PROGRESS_LEGACY_STALE_S = 86400.0
TMP_STALE_S = 3600.0
# failfirst/ and td/ records untouched this long are aged out by sweep() (both are caches).
RECORD_RETENTION_S = 7 * 86400.0
SWEEP_STAMP = "sweep.stamp"
WARM_PRIO = 3
# The packages whose sources live under core/ and share its target dir.
CORE_WORKSPACE_PKGS = frozenset({"nucleos-core", "nucleos-app", "nucleos-http", "nucleos-daemon", "nucleos-base"})
WARM_ARGV = ["cargo", "test", "-p", "nucleos-core", "-p", "nucleos-app", "-p", "nucleos-http", "-p", "nucleos-daemon", "--no-run"]


# --------------------------------------------------------------------------- liveness


def _win_nt_ctime(pid: int):
    """Creation time (FILETIME units, as GetProcessTimes) from the system process snapshot,
    which needs no handle on the target; None when it cannot be read."""
    try:
        import ctypes

        ntdll = ctypes.WinDLL("ntdll")
        query = ntdll.NtQuerySystemInformation
        query.argtypes = [ctypes.c_int, ctypes.c_void_p, ctypes.c_ulong,
                          ctypes.POINTER(ctypes.c_ulong)]
        query.restype = ctypes.c_long
        SYSTEM_PROCESS_INFORMATION = 5
        STATUS_INFO_LENGTH_MISMATCH = 0xC0000004
        # SYSTEM_PROCESS_INFORMATION: NextEntryOffset (ULONG) at 0, CreateTime at 32, ImageName
        # (UNICODE_STRING) at 56, BasePriority, then UniqueProcessId: 80 on x64, 68 on x86.
        pid_at = 80 if ctypes.sizeof(ctypes.c_void_p) == 8 else 68
        size = 1 << 20
        for _ in range(8):
            buf = ctypes.create_string_buffer(size)
            needed = ctypes.c_ulong()
            status = query(SYSTEM_PROCESS_INFORMATION, buf, size,
                           ctypes.byref(needed)) & 0xFFFFFFFF
            if status != STATUS_INFO_LENGTH_MISMATCH:
                break
            # Processes can appear between the two calls: ask for more than was needed.
            size = max(size * 2, needed.value + (1 << 16))
        if status != 0:
            return None
        at = 0
        while True:
            if ctypes.c_void_p.from_buffer(buf, at + pid_at).value == pid:
                return ctypes.c_longlong.from_buffer(buf, at + 32).value or None
            step = ctypes.c_ulong.from_buffer(buf, at).value
            if not step:
                return None
            at += step
    except Exception:
        return None


def _win_proc_identity(pid: int):
    import ctypes
    from ctypes import wintypes

    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    k32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    k32.OpenProcess.restype = wintypes.HANDLE
    k32.GetExitCodeProcess.argtypes = [wintypes.HANDLE, ctypes.POINTER(wintypes.DWORD)]
    k32.GetExitCodeProcess.restype = wintypes.BOOL
    k32.GetProcessTimes.argtypes = [wintypes.HANDLE] + [ctypes.POINTER(wintypes.FILETIME)] * 4
    k32.GetProcessTimes.restype = wintypes.BOOL
    k32.CloseHandle.argtypes = [wintypes.HANDLE]

    PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
    handle = k32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
    if not handle:
        # Access denied still means the process exists; anything else means it is gone. The
        # creation time is still needed (a dead holder's pid gets reused by service processes,
        # which deny access), so it is read without a handle.
        if ctypes.get_last_error() != 5:
            return False, None
        return True, _win_nt_ctime(pid)
    try:
        code = wintypes.DWORD()
        if not k32.GetExitCodeProcess(handle, ctypes.byref(code)):
            return False, None
        if code.value != STILL_ACTIVE:
            return False, None
        c, e, k, u = (wintypes.FILETIME() for _ in range(4))
        ctime = None
        if k32.GetProcessTimes(handle, ctypes.byref(c), ctypes.byref(e),
                               ctypes.byref(k), ctypes.byref(u)):
            ctime = (c.dwHighDateTime << 32) | c.dwLowDateTime
        return True, ctime
    finally:
        k32.CloseHandle(handle)


def proc_identity(pid: int):
    """(alive, creation_time). creation_time is None where it cannot be read."""
    try:
        pid = int(pid)
        if pid <= 0:
            return False, None
        if os.name == "nt":
            return _win_proc_identity(pid)
        try:
            raw = Path(f"/proc/{pid}/stat").read_text()
            # Field 22 (starttime), counted after the parenthesised command name.
            fields = raw[raw.rindex(")") + 2:].split()
            if fields[0] == "Z":
                return False, None
            return True, int(fields[19])
        except (OSError, ValueError, IndexError):
            pass
        try:
            os.kill(pid, 0)
            return True, None
        except ProcessLookupError:
            return False, None
        except PermissionError:
            return True, None
    except Exception:
        return False, None


def is_alive(pid, ctime=None) -> bool:
    """Alive, and (when both creation times are known) the same process, not a reused pid."""
    alive, now = proc_identity(pid)
    if not alive:
        return False
    if ctime is not None and now is not None and ctime != now:
        return False
    return True


def _start_unix(start):
    """A proc_identity creation time as unix seconds, or None where it cannot be converted."""
    try:
        if os.name == "nt":
            return start / 1e7 - 11644473600
        # /proc starttime counts clock ticks since boot; btime is truncated to the second,
        # so the result errs early (towards keeping the record).
        btime = next(int(line.split()[1])
                     for line in Path("/proc/stat").read_text().splitlines()
                     if line.startswith("btime "))
        return btime + start / os.sysconf("SC_CLK_TCK")
    except Exception:
        return None


def _legacy_reused(pid, rec: dict, path: Path) -> bool:
    """A record with no creation time whose pid now belongs to a process that started after
    the record was last written, so cannot be the one that wrote it. False on any doubt."""
    if rec.get("ctime") is not None:
        return False
    _, now = proc_identity(pid)
    if now is None:
        return False
    started = _start_unix(now)
    try:
        return started is not None and started > path.stat().st_mtime
    except OSError:
        return False


# ----------------------------------------------------------------------------- mutex


def _wait_mod():
    """Lock-free waiting helpers (scripts/heavy_wait.py), or None: they must never stop a run."""
    global _HW
    if _HW is False:
        try:
            here = str(Path(__file__).resolve().parent)
            if here not in sys.path:
                sys.path.insert(0, here)
            import heavy_wait  # type: ignore

            _HW = heavy_wait
        except Exception:
            _HW = None
    return _HW


_HW = False
_ALIVE = None
MUTEX_ACQUIRES = 0  # Mutex acquisitions made by this process (the contention test reads it)


def _alive_c(pid, ctime=None) -> bool:
    """is_alive through a ~1.5 s per-process cache (NUCLEOS_HEAVY_ALIVE_TTL_S): one poll of
    the queue and held records used to cost an OpenProcess + GetProcessTimes per record."""
    global _ALIVE
    hw = _wait_mod()
    if hw is None:
        return is_alive(pid, ctime)
    if _ALIVE is None:
        _ALIVE = hw.AliveCache(lambda p, c: is_alive(p, c),
                               _env_float("NUCLEOS_HEAVY_ALIVE_TTL_S", 1.5))
    return _ALIVE.check(pid, ctime)


# The mutex dirs this process holds right now; an owner record naming this process for a dir
# not in here is a leftover of its own (see Mutex._stale).
_MUTEX_HELD: set[str] = set()
# Makes "the dir changes" and "_MUTEX_HELD changes" one step for the threads of this process:
# mkdir+add (acquire), remove+discard (release), and _stale's owner read + set test (with the
# stale rmtree). Without it a thread could mkdir between another's remove and discard, lose its
# entry to that discard, and a third thread would call the live mutex its own leftover.
_HELD_LOCK = threading.RLock()


class _NoMutex:
    """Stand-in for a Mutex that a lock-free poll did not need; `mark` is a no-op."""

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        return False

    def mark(self, name: str) -> None:
        pass


class MutexBusy(TimeoutError):
    """The mutex stayed held by a live owner: contention, not a broker bug."""


class MutexUnwritable(Exception):
    """The state dir refuses `mkdir .mutex` and nothing is there (read-only sandbox): not
    contention. Deliberately not a TimeoutError, so callers fail open instead of reporting busy."""


class BrokerDead(Exception):
    """The broker mutex stayed unreachable for so long that waiting on it is pointless. Not a
    MutexBusy (an open-ended wait has no timeout to report) and never a reason to run the
    command unbrokered."""


def _patiently(fn, wait_cap: float):
    """Run `fn`, which takes the broker mutex, on behalf of a request that is waiting. With an
    explicit `wait_cap` a busy mutex raises as it always did (exit 75). With none, keep trying:
    contention passes, and only NUCLEOS_HEAVY_BROKER_DEAD_S of it means the broker is dead."""
    t0 = time.time()
    while True:
        try:
            return fn()
        except MutexBusy as busy:
            if wait_cap != float("inf"):
                raise
            limit = _env_float("NUCLEOS_HEAVY_BROKER_DEAD_S", DEFAULT_BROKER_DEAD_S)
            if time.time() - t0 >= limit:
                raise BrokerDead(f"{busy} for {int(time.time() - t0)}s") from busy
            time.sleep(MUTEX_POLL_S)


class _WaitMutex:
    """`with Mutex(directory)` for a waiter: entered through `_patiently`."""

    def __init__(self, directory: Path, wait_cap: float) -> None:
        self.directory = directory
        self.wait_cap = wait_cap
        self._mutex = None

    def __enter__(self):
        def take():
            mutex = Mutex(self.directory)
            entered = mutex.__enter__()
            self._mutex = mutex
            return entered

        return _patiently(take, self.wait_cap)

    def __exit__(self, *exc):
        return self._mutex.__exit__(*exc)


# Consecutive PermissionErrors with no mutex path before the dir counts as unwritable. A pending
# delete (Windows) clears within a few polls; a read-only dir never does.
MUTEX_UNWRITABLE_AFTER = 5


def _path_present(path: Path) -> bool:
    """True unless the path is definitely absent (a pending delete answers access-denied)."""
    try:
        os.stat(path)
        return True
    except (FileNotFoundError, NotADirectoryError):
        return False
    except OSError:
        return True


def _dir_writable(directory: Path) -> bool:
    """True when a file can be created in `directory`. A read-only sandbox answers no; a writable
    dir whose `.mutex` mkdir is denied (a pending delete, an ACL on that one path) answers yes."""
    probe = directory / f".write-probe-{os.getpid()}-{time.time_ns()}"
    try:
        fd = os.open(str(probe), os.O_WRONLY | os.O_CREAT | os.O_EXCL)
    except OSError:
        return False
    try:
        os.close(fd)
    finally:
        try:
            os.unlink(str(probe))
        except OSError:
            pass
    return True


_SLOW_SAMPLER = None


def _slow_keep(reason: str) -> bool:
    """Whether this `slow` Mutex event is logged (1 in N per reason; fail-open: log it)."""
    global _SLOW_SAMPLER
    try:
        if _SLOW_SAMPLER is None:
            _SLOW_SAMPLER = _logs_mod().SlowSampler()
        return _SLOW_SAMPLER.keep(reason)
    except Exception:
        return True


class Mutex:
    """`mkdir $DIR/.mutex` plus an `owner` file. Stale when the owner is dead (or unreadable
    for over 5 s; age alone never condemns a live owner), or when the owner is this very process and it does not hold it; a stale one is
    removed and the acquisition retried."""

    def __init__(self, state_dir: Path, timeout: float = MUTEX_WAIT_S, quiet: bool = False):
        self.path = Path(state_dir) / ".mutex"
        self.timeout = timeout
        self.quiet = quiet  # a skippable caller: MutexBusy without a `timeout` trace row
        self.held = False
        try:
            self.site = sys._getframe(1).f_code.co_name
        except Exception:
            self.site = "?"
        self.waited = 0.0
        self.t_held = 0.0
        self.n_exists = self.n_perm = 0
        self.steps = None
        self._boost = None
        self.boosted = False

    def mark(self, name: str) -> None:
        """Time since the previous mark (or the acquisition) inside the hold, for the slow row."""
        if self.steps is not None:
            self.steps.mark(name)

    def _trace(self, row: dict) -> None:
        try:
            row = dict(row, v=LOG_VERSION, ts=time.strftime("%Y-%m-%dT%H:%M:%S%z"),
                       site=self.site, pid=os.getpid(), waited_s=round(self.waited, 3),
                       n_exists=self.n_exists, n_perm=self.n_perm)
            _append_bytes(self.path.parent / "mutex.jsonl",
                          (json.dumps(row) + "\n").encode("utf-8"))
        except Exception:
            pass

    def _trace_timeout(self) -> None:
        row: dict = {"event": "timeout"}
        try:
            row["dir_age_s"] = round(time.time() - self.path.stat().st_mtime, 3)
        except OSError:
            row["dir_age_s"] = None
        try:
            owner = json.loads((self.path / "owner").read_text())
            row["owner"] = owner
            row["owner_alive"] = is_alive(owner.get("pid"), owner.get("ctime"))
            t = owner.get("t")
            row["owner_held_s"] = round(time.time() - float(t), 3) if t else None
        except (OSError, ValueError, TypeError):
            row["owner"] = None
            row["owner_alive"] = None
            row["owner_held_s"] = None
        try:
            row["queue_len"] = len(os.listdir(self.path.parent / "queue"))
        except OSError:
            row["queue_len"] = None
        self._trace(row)

    def _stale(self) -> bool:
        with _HELD_LOCK:
            return self._stale_locked()

    def _stale_locked(self) -> bool:
        try:
            age = time.time() - self.path.stat().st_mtime
        except OSError:
            return False  # vanished meanwhile: the retry will take it
        if age < MUTEX_FRESH_S:
            # Not reading `owner` also defers the own-pid rule below by under MUTEX_FRESH_S.
            return False
        try:
            owner = json.loads((self.path / "owner").read_text())
            if owner.get("pid") == os.getpid() and str(self.path) not in _MUTEX_HELD:
                # Our own release left it behind (2026-10-07: 30388 waited 30 s on itself,
                # and six queued commands gave up on the queue together). Alive, so the
                # liveness check below would never call it stale.
                return True
            return not is_alive(owner.get("pid"), owner.get("ctime"))
        except (OSError, ValueError):
            # No readable owner yet: its creator may be between mkdir and the write.
            # Age decides only here, where there is no live owner to protect.
            return age > 5.0

    def _break_stale(self) -> bool:
        """Remove a stale mutex under a breaker lock. Two waiters that both judged it stale
        must not both delete it: the second would delete the FIRST one's fresh mutex and both
        would hold it. Only the holder of `<mutex>.break` removes, and it re-checks first."""
        brk = self.path.with_name(self.path.name + ".break")
        try:
            brk.mkdir()
        except (FileExistsError, PermissionError):
            try:  # a breaker that crashed mid-removal must not wedge the broker for good
                if time.time() - brk.stat().st_mtime > 10.0:
                    shutil.rmtree(brk, ignore_errors=True)
            except OSError:
                pass
            return False
        try:
            with _HELD_LOCK:  # verdict and removal as one step against this process's threads
                if self._stale():
                    shutil.rmtree(self.path, ignore_errors=True)
            return True
        finally:
            shutil.rmtree(brk, ignore_errors=True)

    def acquire(self) -> None:
        t0 = time.time()
        deadline = t0 + self.timeout
        hard_cap = t0 + self.timeout * MUTEX_WAIT_CAP_X
        min_attempts = max(1, int(self.timeout / MUTEX_POLL_S * MUTEX_MIN_ATTEMPTS_FRAC))
        self.path.parent.mkdir(parents=True, exist_ok=True)
        perm_streak = 0
        while True:
            try:
                with _HELD_LOCK:
                    self.path.mkdir()
                    _MUTEX_HELD.add(str(self.path))
                break
            except (FileExistsError, PermissionError) as exc:
                # Windows answers a mkdir on a directory whose delete is still pending
                # with "access denied", not "exists".
                if isinstance(exc, PermissionError):
                    self.n_perm += 1
                    # Denied while nothing is there: the dir is unwritable, not contended.
                    perm_streak = 0 if _path_present(self.path) else perm_streak + 1
                    # The streak alone could be a denied path in a writable dir, which is
                    # contention: also require that the dir itself refuses a file.
                    if perm_streak >= MUTEX_UNWRITABLE_AFTER and not _dir_writable(
                            self.path.parent):
                        sys.stderr.write(
                            f"heavy: state dir {self.path.parent} is not writable; "
                            "running unbrokered\n")
                        raise MutexUnwritable(f"cannot create {self.path}") from exc
                else:
                    self.n_exists += 1
                    perm_streak = 0
                if self._stale() and self._break_stale():
                    continue
                now = time.time()
                # A stalled machine can pass the deadline inside one iteration (2026-10-22:
                # n_exists=1, owner_held_s 0.1); require the minimum attempts unless capped.
                attempts = self.n_exists + self.n_perm
                if (now > deadline and attempts >= min_attempts) or now > hard_cap:
                    self.waited = now - t0
                    if not self.quiet:
                        self._trace_timeout()
                    raise MutexBusy("broker mutex busy")
                time.sleep(MUTEX_POLL_S)
        self.held = True
        global MUTEX_ACQUIRES
        MUTEX_ACQUIRES += 1
        hw = _wait_mod()
        if hw is not None:
            try:
                # A holder starved by 4-5 heavy jobs stalled 1-40 s in a sub-millisecond hold.
                self._boost = hw.boost()
                self.boosted = self._boost is not None
                self.steps = hw.Steps()
            except Exception:
                self._boost = None
        self.t_held = time.time()
        self.waited = self.t_held - t0
        _, ctime = proc_identity(os.getpid())
        try:
            (self.path / "owner").write_text(json.dumps(
                {"pid": os.getpid(), "ctime": ctime, "site": self.site, "t": self.t_held}))
        except OSError:
            pass

    def release(self) -> None:
        if self.held:
            self.held = False
            held = time.time() - self.t_held
            self.mark("release")
            with _HELD_LOCK:  # no thread may mkdir between the removal and the discard
                self._remove()
                _MUTEX_HELD.discard(str(self.path))
            if self._boost is not None:
                hw = _wait_mod()
                if hw is not None:
                    hw.restore(self._boost)
                self._boost = None
            if held >= MUTEX_TRACE_S or self.waited >= MUTEX_TRACE_S:
                # Sampled 1 in N per reason (held / waited): the log must not feed the convoy.
                reason = "held" if held >= MUTEX_TRACE_S else "waited"
                # A threshold lowered below the default is a debugging setup: keep every event.
                if MUTEX_TRACE_S < 1.0 or _slow_keep(reason):
                    row = {"event": "slow", "reason": reason, "held_s": round(held, 3),
                           "boosted": self.boosted}
                    if self.steps is not None:
                        row["steps"] = dict(self.steps.data)
                    self._trace(row)

    def _remove(self) -> None:
        # Windows refuses to delete `owner` while a waiter's _stale() has it open, and a dir
        # with `owner` still in it cannot go: retry the file with the dir, not the dir alone.
        for _ in range(50):
            try:
                (self.path / "owner").unlink()
            except FileNotFoundError:
                pass
            except OSError:
                time.sleep(0.02)
                continue
            try:
                self.path.rmdir()
                return
            except FileNotFoundError:
                return
            except OSError:
                time.sleep(0.02)
        shutil.rmtree(self.path, ignore_errors=True)

    def __enter__(self):
        self.acquire()
        return self

    def __exit__(self, *exc):
        self.release()
        return False


# ------------------------------------------------------------------------ Job object


def make_kill_on_close_job():
    """A Windows Job object that kills its processes when the last handle closes.
    Returns the handle (keep it open for the broker's life) or None."""
    if os.name != "nt":
        return None
    import ctypes
    from ctypes import wintypes

    k32 = ctypes.WinDLL("kernel32", use_last_error=True)

    class BASIC(ctypes.Structure):
        _fields_ = [
            ("PerProcessUserTimeLimit", ctypes.c_int64),
            ("PerJobUserTimeLimit", ctypes.c_int64),
            ("LimitFlags", wintypes.DWORD),
            ("MinimumWorkingSetSize", ctypes.c_size_t),
            ("MaximumWorkingSetSize", ctypes.c_size_t),
            ("ActiveProcessLimit", wintypes.DWORD),
            ("Affinity", ctypes.c_size_t),
            ("PriorityClass", wintypes.DWORD),
            ("SchedulingClass", wintypes.DWORD),
        ]

    class IO(ctypes.Structure):
        _fields_ = [(n, ctypes.c_uint64) for n in (
            "ReadOperationCount", "WriteOperationCount", "OtherOperationCount",
            "ReadTransferCount", "WriteTransferCount", "OtherTransferCount")]

    class EXT(ctypes.Structure):
        _fields_ = [
            ("BasicLimitInformation", BASIC),
            ("IoInfo", IO),
            ("ProcessMemoryLimit", ctypes.c_size_t),
            ("JobMemoryLimit", ctypes.c_size_t),
            ("PeakProcessMemoryUsed", ctypes.c_size_t),
            ("PeakJobMemoryUsed", ctypes.c_size_t),
        ]

    k32.CreateJobObjectW.argtypes = [ctypes.c_void_p, wintypes.LPCWSTR]
    k32.CreateJobObjectW.restype = wintypes.HANDLE
    k32.SetInformationJobObject.argtypes = [
        wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD]
    k32.SetInformationJobObject.restype = wintypes.BOOL

    job = k32.CreateJobObjectW(None, None)
    if not job:
        return None
    info = EXT()
    info.BasicLimitInformation.LimitFlags = 0x2000  # JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
    JobObjectExtendedLimitInformation = 9
    if not k32.SetInformationJobObject(
        job, JobObjectExtendedLimitInformation, ctypes.byref(info), ctypes.sizeof(info)
    ):
        return None
    return job


def assign_to_job(job, proc) -> bool:
    if job is None or os.name != "nt":
        return False
    import ctypes
    from ctypes import wintypes

    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    k32.AssignProcessToJobObject.argtypes = [wintypes.HANDLE, wintypes.HANDLE]
    k32.AssignProcessToJobObject.restype = wintypes.BOOL
    return bool(k32.AssignProcessToJobObject(job, int(proc._handle)))


def job_cpu_seconds(job) -> float | None:
    """User + kernel CPU of every process the job has held, those already gone included
    (rustc, a test binary, tsc's node): the work done so far, whatever the wall clock did."""
    if job is None or os.name != "nt":
        return None
    import ctypes
    from ctypes import wintypes

    class ACCOUNTING(ctypes.Structure):
        _fields_ = [
            ("TotalUserTime", ctypes.c_int64),
            ("TotalKernelTime", ctypes.c_int64),
            ("ThisPeriodTotalUserTime", ctypes.c_int64),
            ("ThisPeriodTotalKernelTime", ctypes.c_int64),
            ("TotalPageFaultCount", wintypes.DWORD),
            ("TotalProcesses", wintypes.DWORD),
            ("ActiveProcesses", wintypes.DWORD),
            ("TotalTerminatedProcesses", wintypes.DWORD),
        ]

    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    k32.QueryInformationJobObject.argtypes = [
        wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD, ctypes.c_void_p]
    k32.QueryInformationJobObject.restype = wintypes.BOOL
    info = ACCOUNTING()
    JobObjectBasicAccountingInformation = 1
    if not k32.QueryInformationJobObject(job, JobObjectBasicAccountingInformation,
                                         ctypes.byref(info), ctypes.sizeof(info), None):
        return None
    return (info.TotalUserTime + info.TotalKernelTime) / 1e7  # 100 ns units


def _tree_pids(root: int, edges) -> list[int]:
    """`root` and its descendants out of (pid, parent pid) pairs, parents before children."""
    kids: dict[int, list[int]] = {}
    for pid, ppid in edges:
        kids.setdefault(ppid, []).append(pid)
    tree, seen = [root], {root}
    for pid in tree:  # grows while it is walked; `seen` survives a cycle from a reused pid
        for kid in kids.get(pid, ()):
            if kid not in seen:
                seen.add(kid)
                tree.append(kid)
    return tree


def _ps_seconds(text: str) -> float:
    """A `ps` TIME column in seconds: `[DD-]HH:MM:SS`, or `M:SS.ss` on macOS."""
    days, _, clock = text.strip().rpartition("-")
    secs = 0.0
    for part in clock.split(":"):
        secs = secs * 60 + float(part)
    return secs + (int(days) * 86400 if days else 0)


def _posix_process_rows() -> dict[int, tuple[int, float]]:
    """pid -> (parent pid, CPU seconds) of every process, from /proc or else from `ps`."""
    rows: dict[int, tuple[int, float]] = {}
    if os.path.exists("/proc/self/stat"):
        tick = os.sysconf("SC_CLK_TCK")
        for name in os.listdir("/proc"):
            if not name.isdigit():
                continue
            try:
                with open(f"/proc/{name}/stat", "rb") as f:
                    # After the `(comm)`, which may hold anything: state, ppid, ... utime, stime.
                    fields = f.read().rpartition(b")")[2].split()
                rows[int(name)] = (int(fields[1]), (int(fields[11]) + int(fields[12])) / tick)
            except (OSError, IndexError, ValueError):
                continue
        return rows
    out = subprocess.run(["ps", "-A", "-o", "pid=,ppid=,time="], stdin=subprocess.DEVNULL,
                         capture_output=True, text=True, timeout=10, check=True).stdout
    for line in out.splitlines():
        try:
            pid, ppid, cpu = line.split()
            rows[int(pid)] = (int(ppid), _ps_seconds(cpu))
        except ValueError:
            continue
    return rows


def _win_process_edges() -> list[tuple[int, int]]:
    """(pid, parent pid) of every process on the machine, from a Toolhelp32 snapshot. Console
    hosts are left out: they are nobody's work, and there is nothing to learn from dumping one."""
    import ctypes
    from ctypes import wintypes

    class ENTRY(ctypes.Structure):
        _fields_ = [
            ("dwSize", wintypes.DWORD),
            ("cntUsage", wintypes.DWORD),
            ("th32ProcessID", wintypes.DWORD),
            ("th32DefaultHeapID", ctypes.c_size_t),
            ("th32ModuleID", wintypes.DWORD),
            ("cntThreads", wintypes.DWORD),
            ("th32ParentProcessID", wintypes.DWORD),
            ("pcPriClassBase", wintypes.LONG),
            ("dwFlags", wintypes.DWORD),
            ("szExeFile", ctypes.c_wchar * 260),
        ]

    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    k32.CreateToolhelp32Snapshot.argtypes = [wintypes.DWORD, wintypes.DWORD]
    k32.CreateToolhelp32Snapshot.restype = wintypes.HANDLE
    for step in (k32.Process32FirstW, k32.Process32NextW):
        step.argtypes = [wintypes.HANDLE, ctypes.POINTER(ENTRY)]
        step.restype = wintypes.BOOL
    k32.CloseHandle.argtypes = [wintypes.HANDLE]

    TH32CS_SNAPPROCESS = 0x2
    snap = k32.CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
    if not snap or snap == wintypes.HANDLE(-1).value:
        raise OSError("no process snapshot")
    edges = []
    try:
        entry = ENTRY()
        entry.dwSize = ctypes.sizeof(ENTRY)
        ok = k32.Process32FirstW(snap, ctypes.byref(entry))
        while ok:
            if entry.szExeFile.lower() != "conhost.exe":
                edges.append((int(entry.th32ProcessID), int(entry.th32ParentProcessID)))
            ok = k32.Process32NextW(snap, ctypes.byref(entry))
    finally:
        k32.CloseHandle(snap)
    return edges


def _win_cpu_seconds(pids) -> float:
    """User + kernel CPU of the processes in `pids` that can still be opened."""
    import ctypes
    from ctypes import wintypes

    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    k32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    k32.OpenProcess.restype = wintypes.HANDLE
    k32.GetProcessTimes.argtypes = [wintypes.HANDLE] + [ctypes.POINTER(wintypes.FILETIME)] * 4
    k32.GetProcessTimes.restype = wintypes.BOOL
    k32.CloseHandle.argtypes = [wintypes.HANDLE]

    PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
    total = 0
    for pid in pids:
        handle = k32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
        if not handle:
            continue
        try:
            c, e, k, u = (wintypes.FILETIME() for _ in range(4))
            if k32.GetProcessTimes(handle, ctypes.byref(c), ctypes.byref(e),
                                   ctypes.byref(k), ctypes.byref(u)):
                for t in (k, u):
                    total += (t.dwHighDateTime << 32) | t.dwLowDateTime
        finally:
            k32.CloseHandle(handle)
    return total / 1e7  # 100 ns units


def _tree_cpu_seconds(root: int) -> float | None:
    """CPU of the processes alive now under `root`, for a child with no job to ask. It falls when
    one of them exits, so only a change means anything. None when it cannot be read, which the
    caller must not take for a stall."""
    try:
        if os.name == "nt":
            return _win_cpu_seconds(_tree_pids(root, _win_process_edges()))
        rows = _posix_process_rows()
        tree = _tree_pids(root, [(pid, row[0]) for pid, row in rows.items()])
        return sum(rows[pid][1] for pid in tree if pid in rows)
    except Exception:
        return None


# ----------------------------------------------------------------------------- queue


def _env_float(name: str, default: float) -> float:
    try:
        v = float(os.environ.get(name, ""))
        return v if v > 0 else default
    except ValueError:
        return default


def stall_secs() -> float:
    """How long a child's tree may use no CPU before it counts as stuck; 0 turns the watcher off.
    Not `_env_float`, which reads "0" as unset."""
    try:
        v = float(os.environ.get("NUCLEOS_HEAVY_STALL_SECS", ""))
    except ValueError:
        return DEFAULT_STALL_S
    return v if v >= 0 else DEFAULT_STALL_S  # a NaN fails this too


def capacity() -> int:
    try:
        return max(1, int(os.environ.get("NUCLEOS_HEAVY_CAPACITY", DEFAULT_CAPACITY)))
    except ValueError:
        return DEFAULT_CAPACITY


def wait_max_s(opt, agent) -> float:
    """--wait-max > NUCLEOS_HEAVY_WAIT_MAX > the child run's Bash timeout minus BASH_MARGIN_S
    (`BASH_DEFAULT_TIMEOUT_MS`, set by the daemon for its CLI children) > unbounded (inf).
    The last bound keeps exit 75 ("busy, retry") ahead of the Bash tool killing the call, which
    would leave the leaf no answer to record. AGENT_WAIT_MAX_S and CALLER_WAIT_MAX_S stay as
    constants for importers; they are no longer the default cap."""
    for raw in (opt, os.environ.get("NUCLEOS_HEAVY_WAIT_MAX")):
        try:
            if raw not in (None, "") and float(raw) > 0:
                return float(raw)
        except ValueError:
            pass
    try:
        bash_s = float(os.environ.get("BASH_DEFAULT_TIMEOUT_MS", "")) / 1000.0
        if 0 < bash_s < float("inf"):
            return max(BASH_MARGIN_S, bash_s - BASH_MARGIN_S)
    except ValueError:
        pass
    return float("inf")


def _unlink(path: Path) -> None:
    """Unlink, retrying briefly on Windows' sharing violation: waiters now read queue, held and
    lock records without the Mutex, so a delete can meet an open reader. Raises like unlink
    once the retries are spent (callers keep their own `except OSError`)."""
    hw = _wait_mod()
    if hw is not None:
        hw.retry_io(path.unlink)
        return
    for _ in range(25):
        try:
            path.unlink()
            return
        except PermissionError:
            time.sleep(0.02)
    path.unlink()


def _entries(directory: Path, reap: bool = True, alive=None) -> list[tuple[Path, dict]]:
    """Records in a state subdirectory. A dead owner (pid gone, or reused: other creation
    time) is removed when `reap`, and never returned. `alive` replaces is_alive (the waiters
    pass the cached one)."""
    alive = alive or is_alive
    out = []
    try:
        files = list(directory.iterdir())
    except OSError:
        # Missing, or removed between a caller's look and this one: the broker deletes
        # empty `.waiters` dirs, and readers outside the Mutex race with that.
        return out
    for f in files:
        try:
            rec = json.loads(f.read_text(encoding="utf-8"))
            pid = rec["pid"]
        except (OSError, ValueError, KeyError, TypeError):
            continue
        if not alive(pid, rec.get("ctime")) or _legacy_reused(pid, rec, f):
            if reap:
                try:
                    _unlink(f)
                except OSError:
                    pass
            continue
        out.append((f, rec))
    return out


def _epoch_ns(path: Path) -> int:
    try:
        return int(path.name.split("-")[1])
    except (IndexError, ValueError):
        return 0


VIP_PRIO = -1  # the VIP lane: orders before everything, never aged, see the module docs
VIP_TAG = "v"  # its queue-file-name prefix: a bare "-1" would be eaten by the split on "-"


def _prio_tag(prio) -> str:
    """The `<prio>` part of a `<prio>-<epoch_ns>-<pid>` queue file name."""
    return VIP_TAG if prio == VIP_PRIO else str(prio)


def _prio_label(prio: int) -> str:
    """`prio=N`, or `prio=VIP` for the VIP lane, as `status` shows it."""
    return "prio=VIP" if prio == VIP_PRIO else f"prio={prio}"


def _wkey(path: Path) -> tuple[int, int]:
    """(priority, arrival) encoded in a `<prio>-<epoch_ns>-<pid>` file name."""
    head = path.name.split("-")[0]
    if head == VIP_TAG:
        prio = VIP_PRIO
    else:
        try:
            prio = int(head)
        except ValueError:
            prio = 1
    return prio, _epoch_ns(path)


LOCK_AGE_STEP_S = 600.0  # a worktree-lock waiter gains one priority level per step waited


QUEUE_AGE_STEP_S = 600.0  # an admission-queue waiter gains one priority level per step waited


def _wkey_aged(path: Path, now_ns: int | None = None) -> tuple[int, int]:
    """`_wkey` with aging: every LOCK_AGE_STEP_S spent waiting lifts the priority one level
    (never below 0), so a low-priority gate is not starved for ever by a steady stream of
    higher-priority arrivals (ticket #117: waits of ~1700 s ending in exit 75). Ties still
    break by arrival, so equal priorities stay FIFO. Used to ORDER waiters only."""
    prio, arrival = _wkey(path)
    try:  # not `_env_float`: it reads "0" as unset, and 0 must turn aging off
        step = float(os.environ.get("NUCLEOS_HEAVY_LOCK_AGE_S", ""))
    except ValueError:
        step = LOCK_AGE_STEP_S
    if step > 0 and arrival > 0 and prio > 0:
        now = time.time_ns() if now_ns is None else now_ns
        prio = max(0, prio - int(max(0, now - arrival) / 1e9 // step))
    return prio, arrival


def _effective_prios(state: Path, items: list[tuple[Path, dict]], alive=None
                     ) -> dict[str, int]:
    """Queue-file name -> effective priority: the entry's own, lifted to the best priority
    of every waiter of any worktree lock held by its pid, or by the session it runs inside
    (`held_by`) (priority inheritance). A queued entry holds no lock of its own."""
    own = {f.name: _int_prio(r.get("prio")) for f, r in items}
    wt = state / "wt"
    if not wt.is_dir():
        return own
    best: dict[int, int] = {}
    for lock in wt.glob("*.lock"):
        try:
            pid = int(json.loads(lock.read_text(encoding="utf-8"))["pid"])
        except (OSError, ValueError, KeyError, TypeError):
            continue
        wdir = wt / (lock.name[: -len(".lock")] + ".waiters")
        for f, _ in _entries(wdir, reap=False, alive=alive):
            best[pid] = min(best.get(pid, 9), _wkey(f)[0])
    for f, r in items:
        for key in ("pid", "held_by"):
            try:
                lifted = best.get(int(r.get(key)))
            except (TypeError, ValueError):
                continue
            if lifted is not None:
                own[f.name] = min(own[f.name], lifted)
    return own


def _reserve_count(value) -> int:
    """A gate reserve as a positive integer; 0 (no reserve) for anything else."""
    try:
        return max(0, int(value))
    except (TypeError, ValueError, OverflowError):
        return 0


def _gate_reserve() -> dict:
    """The request record fields of a project that reserves gate units (set by the daemon on a
    brokered unit: NUCLEOS_HEAVY_PROJECT and NUCLEOS_HEAVY_RESERVE); empty without one."""
    project = os.environ.get("NUCLEOS_HEAVY_PROJECT", "").strip()
    n = _reserve_count(os.environ.get("NUCLEOS_HEAVY_RESERVE"))
    return {"project": project, "reserve": n} if project and n else {}


def _apply_reserve(order: list, keyed: dict, state: Path, alive=None, view=None) -> list:
    """Gate reserve: while a project holds fewer jobs than its reserve, its first waiters in
    `order` (as many as are missing) go ahead of every waiter but the VIP lane. The others keep
    their place. Only the order changes: each still has to fit to be admitted."""
    if not any(_reserve_count(r.get("reserve")) for _, r in order):
        return order
    taken = collections.Counter(
        str(r.get("project") or "") for _, r in _entries(state / "held", reap=False, alive=alive))
    band: dict[int, int] = {}
    for it in order:
        project = str(it[1].get("project") or "")
        reserved = bool(project) and taken[project] < _reserve_count(it[1].get("reserve"))
        # A waiter the tree lanes refuse is never promoted: it would block the head.
        if reserved and view is not None and keyed[id(it)][0] > VIP_PRIO:
            reserved = not view.check(it[1])["reserved"]
        if reserved:
            taken[project] += 1
        band[id(it)] = 0 if keyed[id(it)][0] <= VIP_PRIO else 1 if reserved else 2
    return sorted(order, key=lambda it: band[id(it)])  # stable: order kept inside a band


def _prio_arrival(items: list[tuple[Path, dict]], state: Path | None = None, alive=None
                  ) -> dict[int, tuple[int, int]]:
    """id(entry) -> (effective priority, arrival epoch_ns): priority inheritance, then aging."""
    eff = _effective_prios(state, items, alive) if state is not None else {}
    try:  # not `_env_float`: it reads "0" as unset, and 0 must turn aging off
        step = float(os.environ.get("NUCLEOS_HEAVY_QUEUE_AGE_S", ""))
    except ValueError:
        step = QUEUE_AGE_STEP_S
    now = time.time_ns()  # once per call, so every entry is aged against the same instant

    def base(it: tuple[Path, dict]) -> tuple[int, int]:
        prio = eff.get(it[0].name, _int_prio(it[1].get("prio")))
        arrival = _epoch_ns(it[0])
        # Aging comes after priority inheritance: the lifted priority is what ages.
        if step > 0 and arrival > 0 and prio > 0:
            prio = max(0, prio - int(max(0, now - arrival) / 1e9 // step))
        return prio, arrival

    return {id(it): base(it) for it in items}


def _queue_kind(rec: dict) -> str:
    """"suite" or "other": overtakes are counted per kind, because a small job admitted past a
    suite held by the suite cap takes nothing that suite is waiting for. Never raises."""
    try:
        return "suite" if _cost_mod().is_suite_class(rec.get("cls")) else "other"
    except Exception:
        return "other"


def _tree_ranks(state: Path | None) -> dict[str, tuple[int, int]]:
    """Tree id -> (open branches, active since epoch_ns) from `<state>/tree_rank.json`, written by
    the daemon. A missing or malformed file is empty and a malformed tree is not listed: those
    trees are ordered by `_tree_ages`. Never raises."""
    if state is None:
        return {}
    try:
        doc = json.loads((state / "tree_rank.json").read_text(encoding="utf-8"))
        entries = list(doc["trees"].items())
    except (OSError, ValueError, KeyError, TypeError, AttributeError, RecursionError):
        return {}
    out: dict[str, tuple[int, int]] = {}
    for tree, v in entries:
        try:
            n, since = int(v["open_branches"]), int(v["active_since_ms"])
        except (KeyError, TypeError, ValueError, OverflowError):
            continue
        if n >= 0 and since >= 0:
            out[str(tree)] = (n, since * 1_000_000)
    return out


def _feature_tree(branch: str, ranks: dict) -> str:
    """The listed tree a `feat/`, `fix/` or `spec/` branch named `<x>` belongs to ("" when none):
    tree `<x>`, or its dated id `<x>-YYYY-MM-DD[letter]` (the branch may drop the date)."""
    kind, _, name = branch.partition("/")
    if kind not in ("feat", "fix", "spec") or not name:
        return ""
    if name in ranks:
        return name
    dated = re.compile(re.escape(name) + r"-\d{4}-\d{2}-\d{2}[a-z]?")
    return max((t for t in ranks if dated.fullmatch(t)), default="")


def _overtaken(state: Path | None) -> dict[str, int]:
    """Kind -> admissions that went past the oldest waiter of that kind since it was last served
    (`<state>/overtaken.json`). Empty on any problem. Never raises."""
    if state is None:
        return {}
    try:
        raw = json.loads((state / "overtaken.json").read_text(encoding="utf-8"))
        return {k: int(v) for k, v in raw.items()}
    except (OSError, ValueError, TypeError, AttributeError, OverflowError, RecursionError):
        return {}


def _note_admission(state: Path, order: list, name: str, alive=None) -> bool:
    """Count the admission of the queue entry `name`, taken from `order`, against the oldest
    waiter of its kind and effective priority; serving that oldest one resets the count. Call it
    under the Mutex, for a real admission only: reading the order never advances anything. True
    when the oldest waiter is now due, so the order in hand is stale. VIP admissions are outside
    the count. Best-effort; never raises."""
    try:
        keyed = _prio_arrival(order, state, alive)
        mine = next(it for it in order if it[0].name == name)
        prio, arrival = keyed[id(mine)]
        if prio <= VIP_PRIO:
            return False
        kind = _queue_kind(mine[1])
        passed = any(keyed[id(it)][0] == prio and keyed[id(it)][1] < arrival
                     and _queue_kind(it[1]) == kind for it in order)
        counts = _overtaken(state)
        old = counts.get(kind, 0)
        counts[kind] = old + 1 if passed else 0
        if counts[kind] != old:
            tmp = state / f"overtaken.{os.getpid()}.tmp"
            tmp.write_text(json.dumps(counts), encoding="utf-8")
            os.replace(tmp, state / "overtaken.json")
        return counts[kind] >= OVERTAKE_MAX
    except Exception:
        return False


def _queue_order(items: list[tuple[Path, dict]], state: Path | None = None, alive=None
                 ) -> list[tuple[Path, dict]]:
    """Admission order of the queue entries. With `state`, priority inheritance, the tree ranks,
    the overtake counts and the gate reserve (`_apply_reserve`) are read from it; nothing here
    advances a count.

    Finish-first: inside one effective priority the gate of the tree nearest to closing goes
    first (fewest open branches, then the longest active; `_tree_ranks`). A tree that is not
    listed follows the listed ones, by the age the broker first saw it (`_tree_ages`). Inside a
    tree the gate of its root or feature branch precedes its leaf gates, then arrival. A feature
    branch of no listed tree counts as 0 open branches: it is closing something (without a rank
    file every feature gate therefore stays ahead of the leaf gates). A `nucleos/run-*` branch
    is not a feature branch.

    Starvation: once OVERTAKE_MAX admissions of a kind went past its oldest waiter
    (`_note_admission`), that waiter goes first in its priority. So the oldest waiter is passed
    at most OVERTAKE_MAX times, and one with p older waiters is served within
    (p + 1) * (OVERTAKE_MAX + 1) admissions of its kind. A bounded count, not an age limit: in a
    backlog of hours every waiter is past any age limit, which made the whole queue FIFO. Here
    arrival order keeps one admission in OVERTAKE_MAX + 1 however long the backlog is.

    Aging (QUEUE_AGE_STEP_S) stays ahead of all this: it only moves a waiter between priorities,
    so under backlog gates meet at priority 0 and the tree decides; a fresh priority 1 gate joins
    them after one step. The head reserve follows whoever is first here, and a due oldest waiter
    that has queued long enough holds it at once.

    With tree lanes (`_lanes`) the lane class comes first, everything above orders inside a class,
    and the overtake count only promotes a class 2 waiter."""
    keyed = _prio_arrival(items, state, alive)
    ages = _tree_ages(state, items)
    ranks = _tree_ranks(state)

    def key(it: tuple[Path, dict]) -> tuple:
        prio, arrival = keyed[id(it)]
        br = str(it[1].get("branch") or "")
        tree = str(it[1].get("tree") or "") or _feature_tree(br, ranks)
        feature = bool(br) and not br.startswith(("tree/", "nucleos/"))
        final = feature or (br.startswith("tree/") and br.endswith("/root"))
        if tree in ranks:
            n, age = ranks[tree]
        else:
            n = 0 if feature else 1 << 62
            age = ages.get(tree, arrival)
        normal = (prio, 1, n, age, 0 if final else 1, arrival)
        old = (prio, 0, arrival) if id(it) in first else normal  # `first`: the due waiters
        if view is None:
            return old
        if prio < 0:  # VIP / postgate: above every class, never limited by a lane
            return (0, *old)
        # With lanes the class comes before the (aged, inherited) priority, so neither ever
        # crosses classes, and the overtake count only reorders class 2.
        passed, cls, rank = lane_keys[id(it)]
        return (1, passed, cls, rank, *(old if cls == 2 else normal))

    view = _lanes(state, items, alive=alive) if state is not None else None
    lane_keys = {id(it): view.order_key(it[1]) for it in items} if view is not None else {}
    counts = _overtaken(state)
    due: dict[tuple[int, str], tuple[int, str, int]] = {}
    for it in items:
        prio, arrival = keyed[id(it)]
        kind = _queue_kind(it[1])
        if (prio > VIP_PRIO and counts.get(kind, 0) >= OVERTAKE_MAX
                and (view is None or lane_keys[id(it)][1] == 2)):
            cand = (arrival, it[0].name, id(it))
            due[prio, kind] = min(due.get((prio, kind), cand), cand)
    first = {c[2] for c in due.values()}
    order = sorted(items, key=lambda it: (key(it), it[0].name))
    return order if state is None else _apply_reserve(order, keyed, state, alive, view)


def _lanes(directory: Path, queued: list, held: list | None = None, alive=None):
    """The tree-lane view of this moment (heavy_lane_admit), or None: admission as without lanes."""
    mod = _sibling_mod("heavy_lane_admit")
    try:
        if mod is None or mod.state_mod.read_active(directory) is None:
            return None
        if held is None:
            held = _entries(directory / "held", reap=False, alive=alive)
        return mod.load(directory, [r for _, r in _fast_split(held)[0]],
                        [r for _, r in queued], capacity())
    except Exception:
        return None


def _take_grant(rec: dict, granted: dict) -> None:
    """Copy onto `rec` what the Mutex holder decided when it admitted it (batch grant)."""
    for key in ("adm", "tree_class", "lent", "lent_from"):
        if granted.get(key) is not None:
            rec[key] = granted[key]


# Admissions of a kind that may pass its oldest waiter before that one goes first: as many as the
# default suite cap, so one admission in four is by arrival.
OVERTAKE_MAX = 3
TREE_SEEN_RETENTION_S = 7 * 86400.0  # a tree key unseen this long is forgotten


def _tree_ages(state: Path | None, items: list[tuple[Path, dict]]) -> dict[str, int]:
    """Tree id -> the epoch_ns the broker first saw it, persisted in `<state>/tree_seen.json`
    (a tree not recorded yet is first seen at its earliest queued arrival). Best-effort writes:
    a lost race only forgets a first-seen time, which the next call re-derives. Never raises."""
    first: dict[str, int] = {}
    for f, r in items:
        t = str(r.get("tree") or "")
        if t:
            first[t] = min(first.get(t, 1 << 62), _epoch_ns(f) or time.time_ns())
    if not first:
        return {}
    if state is None:
        return first
    path = state / "tree_seen.json"
    try:
        seen = json.loads(path.read_text(encoding="utf-8"))
        if not isinstance(seen, dict):
            seen = {}
    except (OSError, ValueError):
        seen = {}
    changed = False
    for t, ns in first.items():
        old = seen.get(t)
        if not isinstance(old, int) or ns < old:
            seen[t] = ns
            changed = True
    out = {t: int(seen[t]) for t in first}
    if changed and _may_write(state):
        cut = time.time_ns() - int(TREE_SEEN_RETENTION_S * 1e9)
        seen = {t: v for t, v in seen.items() if isinstance(v, int) and (v > cut or t in first)}
        try:
            tmp = path.with_name(f"tree_seen.{os.getpid()}.tmp")
            tmp.write_text(json.dumps(seen), encoding="utf-8")
            os.replace(tmp, path)
        except OSError:
            pass
    return out


def _git_branch(cwd: str) -> str:
    """The checked-out branch of `cwd` ("" when detached, not a repo or git is slow)."""
    try:
        r = subprocess.run(["git", "rev-parse", "--abbrev-ref", "HEAD"], cwd=cwd, timeout=5,
                           capture_output=True, text=True, check=False)
        out = r.stdout.strip() if r.returncode == 0 else ""
    except (OSError, subprocess.SubprocessError):
        return ""
    return "" if out == "HEAD" else out


def _request_tree(branch: str) -> str | None:
    """The request's tree id: NUCLEOS_TREE_ID, else the one in a `tree/<id>/<leaf>` branch, so
    leaf, branch gate and final gate requests of one tree share it."""
    return os.environ.get("NUCLEOS_TREE_ID") or _branch_tree_id(branch) or None


def _branch_tree_id(branch: str) -> str | None:
    """`x` of a `tree/x/<leaf>` branch, else None."""
    parts = branch.split("/")
    return parts[1] if len(parts) >= 3 and parts[0] == "tree" and parts[1] else None


def _tree_key(rec: dict) -> str | None:
    """The tree a queue record belongs to: its tree id when it has one, else its worktree
    path cut at `.claude/worktrees/<name>`, else None (one shared group)."""
    tree = rec.get("tree")
    if tree:
        return str(tree)
    wt = rec.get("worktree")
    if not wt:
        return None
    norm = str(wt).replace("\\", "/").rstrip("/")
    marker = "/.claude/worktrees/"
    i = norm.find(marker)
    if i >= 0:
        rest = norm[i + len(marker):].split("/", 1)[0]
        return "wt:" + norm[: i + len(marker)] + rest
    return "wt:" + norm


def _disk_sample(hc, directory: Path, force: bool = False) -> dict | None:
    """The disk-pressure signal for dynamic admission (hc.disk_probe, cached in
    `directory/disk.json`), sampled for the drives of the target dir root and the cwd. None on
    any failure. Call it OUTSIDE the Mutex: a fresh sample blocks for its window.

    Also None, without sampling, when `directory/held` has no entry (or does not exist): with
    nothing held `dynamic_fit` admits the head "alone" and never reads the disk signal, so a
    cold cache would only cost a blocking sample for nothing. The check is a lock-free scandir;
    a stray tmp or dead-pid file there only costs one extra sample, and a scandir error falls
    through to sampling."""
    held = directory / "held"
    try:
        with os.scandir(held) as it:
            if next(it, None) is None and not force:
                return None
    except FileNotFoundError:
        if not force:
            return None
    except OSError:
        pass
    try:
        tree = os.environ.get(TREE_TARGET_ENV)  # it may sit on a drive of its own
        paths = [_td_root(), Path.cwd()] + ([Path(tree)] if tree else [])
        sample = hc.disk_probe(directory, paths)
    except Exception:
        return None
    # Linux has no PDH: heavy_disk reads /proc/diskstats. Either way the queue-depth rule (limit
    # proportional to the host) is folded in. Fail-open: any error keeps the probe's own answer.
    try:
        hd = _sibling_mod("heavy_disk")
        if hd is not None:
            return hd.admission_sample(sample, directory, hc.disk_threshold())
    except Exception:
        pass
    return sample


def _queued_line(position: int, hold: float | str | None) -> str:
    """The one stderr line of a request entering the token queue; `hold` is the disk busy % while
    the head is held by the disk rule, or the text of the suite-cap rule, else None."""
    if isinstance(hold, str):
        why = f"; {hold}"
    else:
        why = f"; disk busy {hold:.0f}%" if hold is not None else ""
    return f"heavy: queued, position {position} in the queue{why} (see `heavy.py status`)\n"


class WaitNotice:
    """A request that has to wait says so once, and once more when it is admitted: nothing in
    between, since every progress line wakes a waiting agent for no news. One request passes
    several waits (cap, worktree lock, token, target slot); they share the two lines."""

    def __init__(self) -> None:
        self.since = None

    def reset(self) -> None:
        self.since = None

    def queued(self, line: str) -> None:
        if self.since is None:
            self.since = time.time()
            sys.stderr.write(line)

    def admitted(self) -> None:
        """Silent for a request that never had to wait."""
        if self.since is None:
            return
        waited = time.time() - self.since
        self.since = None
        sys.stderr.write(f"heavy: admitted after {int(waited)}s in the queue\n")


NOTICE = WaitNotice()


def _probe_ttl() -> float:
    return _env_float("NUCLEOS_HEAVY_PROBE_TTL_S", 2.0)


def _read_shared_probe(directory: Path, now: float | None = None) -> dict | None:
    """The dynamic probe another waiter sampled recently (`probe.json`, {"ts", "probe"}), or None
    when there is none, it is unreadable, or it is older than NUCLEOS_HEAVY_PROBE_TTL_S (2 s)."""
    try:
        c = json.loads((directory / "probe.json").read_text(encoding="utf-8"))
        t = time.time() if now is None else now
        p = c["probe"]
        if isinstance(p, dict) and 0 <= t - float(c["ts"]) <= _probe_ttl():
            return p
    except (OSError, ValueError, KeyError, TypeError):
        pass
    return None


def _write_shared_probe(directory: Path, p: dict, ts: float | None = None) -> None:
    if not _may_write(directory):
        return
    tmp = directory / f"probe.json.{os.getpid()}.tmp"
    try:
        tmp.write_text(json.dumps({"ts": time.time() if ts is None else ts, "probe": p}),
                       encoding="utf-8")
        hw = _wait_mod()
        if hw is not None:
            hw.retry_io(lambda: os.replace(tmp, directory / "probe.json"))
        else:
            os.replace(tmp, directory / "probe.json")
    except Exception:
        try:
            tmp.unlink()
        except OSError:
            pass


_LAST_SNAPSHOT = [0.0]


def _auto_snapshot(hc, directory: Path, p: dict, dk: dict | None, force: bool = False):
    """Write headroom.json (and advance the auto controllers) from one sample, at most once a
    second per process unless `force`. Fail-open: returns the snapshot or None."""
    try:
        now = time.time()
        if not force and now - _LAST_SNAPSHOT[0] < _env_float("NUCLEOS_HEAVY_SNAPSHOT_MIN_S", 1.0):
            return None
        _LAST_SNAPSHOT[0] = now
        return hc.auto_tick(directory, p, dk)
    except Exception:
        return None


def _poll_probe(hc, directory: Path, was_head: bool) -> tuple[dict | None, bool]:
    """(probe, probed) for one dynamic poll. A fresh shared sample is reused by anyone, so a
    waiter that has just become head decides at once; only a waiter that was the head on the
    previous poll samples (blocking, OUTSIDE the Mutex) and publishes the result. With a fake
    probe (tests) there is nothing to share: the sample is instant and never cached."""
    if os.environ.get("NUCLEOS_HEAVY_FAKE_PROBE"):
        return (hc.dynamic_probe(), True) if was_head else (None, False)
    p = _read_shared_probe(directory)
    if p is not None:
        return p, True
    if not was_head:
        return None, False
    p = hc.dynamic_probe()
    if p is not None:
        _write_shared_probe(directory, p)
    return p, True


def _granted(held_dir: Path, me: int, rec: dict, qname: str) -> dict | None:
    """My held record when another process admitted me on my behalf: it names this very queue
    entry (`grant`) and has my pid and creation time. None when absent, torn, or a record of
    some other admission."""
    try:
        h = json.loads((held_dir / str(me)).read_text(encoding="utf-8"))
        if (h.get("pid") == me and h.get("ctime") == rec.get("ctime")
                and h.get("grant") == qname):
            return h
    except (OSError, ValueError, AttributeError):
        pass
    return None


# Followers one Mutex pass may grant on top of the head. It equals the dynamic default ceiling
# (DEFAULT_DYNAMIC_MAX_JOBS): admission never holds more than that many jobs anyway, so a larger
# batch could not be used, and each grant is two small file operations that run under the Mutex.
BATCH_MAX = 8


# --- Lock at admission, queue dedup and fast lane (spec broker-espera-agnostica 3.6, 3.7) -----
# A request that needs its worktree lock carries `rec["lock"]` and takes the lock only when it is
# admitted: a queued entry holds none. It waits in `<hash>.waiters` while somebody else holds the
# lock and in queue/ while it is free.

LANE_FAST = "fast"
FAST_LOG_TAIL_BYTES = 2 * 1024 * 1024


def _sibling_mod(name: str):
    """A module next to this file (heavy_dedup, heavy_fastlane), or None: without it the feature
    is off, a run is never stopped."""
    try:
        here = str(Path(__file__).resolve().parent)
        if here not in sys.path:
            sys.path.insert(0, here)
        return __import__(name)
    except Exception:
        return None


def _lane_beat(directory: Path, own: dict | None = None, **kw) -> None:
    """Refresh the lane files when they are due (heavy_lane_state); changes no admission."""
    mod = _sibling_mod("heavy_lane_state")
    if mod is not None:
        mod.beat(directory, capacity=capacity, own=own,
                 records=lambda sub: [r for _, r in _entries(directory / sub, reap=False)], **kw)


_LANE_REQ: dict = {}  # this process's request until its log row is written: rec, t_enq, t_start


def _lane_row(row: dict, directory: Path | None = None) -> dict | None:
    """Put the D5 lane fields in the request's log row; returns its record, once."""
    req = dict(_LANE_REQ)
    _LANE_REQ.clear()
    mod = _sibling_mod("heavy_lane_state") if req else None
    if mod is None:
        return None
    try:
        end = int(time.time() * 1000)
        admit = _sibling_mod("heavy_lane_admit")
        if admit is not None and directory is not None and req["rec"].get("lent"):
            admit.finish(directory, req["rec"], req.get("t_start"), end,
                         [r for _, r in _entries(directory / "queue", reap=False)])
        mod.record_fields(req["rec"], row, req["t_enq"], req.get("t_start"), end)
    except Exception:
        return None
    return req["rec"]


def _lock_busy(directory: Path, rec: dict) -> bool:
    """Whether another LIVE process holds the lock `rec` needs. An unparsable lock file (being
    written) counts as busy."""
    spec = rec.get("lock")
    if not spec:
        return False
    lock, _ = _lock_paths(directory, spec["h"])
    try:
        cur = json.loads(lock.read_text(encoding="utf-8"))
        return cur["pid"] != rec.get("pid") and is_alive(cur["pid"], cur.get("ctime"))
    except FileNotFoundError:
        return False
    except (OSError, ValueError, KeyError, TypeError):
        return True


def _take_lock(directory: Path, rec: dict) -> None:
    """Write the lock record of an entry being admitted. Call under the Mutex, lock free."""
    spec = rec.get("lock")
    if not spec:
        return
    lock, _ = _lock_paths(directory, spec["h"])
    lock.parent.mkdir(parents=True, exist_ok=True)
    held = dict(rec, worktree=spec["root"], hold=False, acquired=time.time(),
                start=time.strftime("%Y-%m-%dT%H:%M:%S%z"))
    held.pop("lock", None)
    if spec.get("warm"):
        held["warm"] = True
    lock.write_text(json.dumps(held), encoding="utf-8")


def _drop_lock(directory: Path, rec: dict) -> None:
    """Take back the lock `_take_lock` wrote for an admission that did not happen."""
    spec = rec.get("lock")
    if not spec:
        return
    lock, _ = _lock_paths(directory, spec["h"])
    try:
        if json.loads(lock.read_text(encoding="utf-8"))["pid"] == rec.get("pid"):
            _unlink(lock)
    except (OSError, ValueError, KeyError, TypeError):
        pass


def _to_waiters(directory: Path, rec: dict, qfile: Path) -> None:
    """Move a queued entry to its lock's waiters (somebody else took the lock). Call under the
    Mutex; the waiter file is written first so the request is never invisible."""
    _, wdir = _lock_paths(directory, rec["lock"]["h"])
    wdir.mkdir(parents=True, exist_ok=True)
    (wdir / qfile.name).write_text(json.dumps(rec), encoding="utf-8")
    try:
        _unlink(qfile)
    except OSError:
        pass


def _entry_name_id(name: str) -> str:
    """`<prio>-<epoch_ns>-<pid>` -> the dedup entry id `<epoch_ns>-<pid>`."""
    return name.split("-", 1)[1]


def _superseded(directory: Path, name: str) -> bool:
    """Whether a newer request for a changed tree replaced the queued entry `name`."""
    dd = _sibling_mod("heavy_dedup")
    if dd is None:
        return False
    try:
        r = dd.read_result(directory, _entry_name_id(name), follow=False)
        return bool(r and r.get("outcome") == dd.OUTCOME_SUPERSEDED)
    except Exception:
        return False


def _dedup_enqueue(directory: Path, rec: dict, argv: list, arrival: int) -> str | None:
    """Enqueue with dedup. Returns the id of an identical QUEUED entry to follow, or None when
    this request queues itself (replacing the oldest queued entry of the same command whose tree
    changed). Running entries are never looked at. NUCLEOS_HEAVY_DEDUP=0 turns it off."""
    dd = _sibling_mod("heavy_dedup")
    if dd is None or os.environ.get("NUCLEOS_HEAVY_DEDUP") == "0":
        return None
    cwd = os.getcwd()
    try:
        state = dd.tree_hash(cwd)  # runs git: outside the Mutex
        rec.update(dd.stamp(rec, cwd, argv, state))
    except Exception:
        return None
    if not rec.get("dedup_key"):
        return None
    name = f"{_prio_tag(rec['prio'])}-{arrival}-{os.getpid()}"
    with Mutex(directory):
        entries = list(_entries(directory / "queue"))
        for wdir in (directory / "wt").glob("*.waiters"):
            entries += _entries(wdir)
        same = dd.find_identical(entries, rec["dedup_key"])
        if same is not None:
            eid = dd.entry_id(same)
            dd.attach(directory, eid, os.getpid(), rec.get("ctime"))
            return eid
        old = dd.find_superseded(entries, cwd, argv, state)
        if old is not None:
            old_eid = dd.entry_id(old)
            # Marked before it is removed: its owner must find the reason, never a bare gap.
            dd.mark_superseded(directory, old_eid, _entry_name_id(name))
            for f, _ in entries:
                if _entry_name_id(f.name) == old_eid:
                    try:
                        _unlink(f)
                    except OSError:
                        pass
        if _lock_busy(directory, rec):
            _, target = _lock_paths(directory, rec["lock"]["h"])
        else:
            target = directory / "queue"
        target.mkdir(parents=True, exist_ok=True)
        (target / name).write_text(json.dumps(rec), encoding="utf-8")
    return None


def _drop_queued_entries(directory: Path | None) -> None:
    """Remove every queue and lock-waiter entry of this process. Never raises."""
    if directory is None:
        return
    for pattern in (f"queue/*-{os.getpid()}", f"wt/*.waiters/*-{os.getpid()}"):
        try:
            for f in directory.glob(pattern):
                _unlink(f)
        except OSError:
            pass


def _dedup_follow(directory: Path, eid: str, deadline: float) -> int | None:
    """Wait for the result of entry `eid` and return its exit code; None when that run vanished
    without one (the caller queues its own). A superseded entry is followed to its replacement;
    with no result from it, the answer is the explicit superseded exit."""
    dd = _sibling_mod("heavy_dedup")
    poll = _env_float("NUCLEOS_HEAVY_POLL_S", 0.5)
    sys.stderr.write(f"heavy: waiting for the result of queued run {eid} (same command, same "
                     "worktree); its output is in that run, not here\n")
    while True:
        r = dd.read_result(directory, eid)
        if r and r.get("outcome") == dd.OUTCOME_DONE:
            sys.stderr.write(f"heavy: that run ended with exit {r['exit']}\n")
            return int(r["exit"])
        replaced = bool(r)
        head = (r or {}).get("by") or eid
        try:
            alive = is_alive(int(head.rsplit("-", 1)[1]), None)
        except (ValueError, IndexError):
            alive = False
        if not alive:
            if dd.read_result(directory, eid) != r:
                continue  # published between the two looks
            if not replaced:
                return None
        if not alive or time.time() >= deadline:
            if replaced:
                sys.stderr.write(
                    f"heavy: superseded (exit {dd.EXIT_SUPERSEDED}): a newer request for a "
                    "changed tree replaced this one and has no result for it; nothing was run "
                    "here\n")
                return dd.EXIT_SUPERSEDED
            sys.stderr.write(
                f"heavy: QUEUE TIMEOUT (exit {EXIT_QUEUE_TIMEOUT}, infra, retryable): the "
                "identical run this one waits on has not finished; try again\n")
            return EXIT_QUEUE_TIMEOUT
        time.sleep(poll)


def _dedup_publish(directory: Path, rec: dict, arrival: int, code: int) -> None:
    """Hand this run's exit code to whoever attached to it. Never raises."""
    dd = _sibling_mod("heavy_dedup")
    if dd is None or not rec.get("dedup_key"):
        return
    try:
        dd.publish_result(directory, f"{arrival}-{rec['pid']}", code)
        dd.prune(directory)
    except Exception as exc:
        sys.stderr.write(f"heavy: could not publish the result: {exc}\n")


def _fast_log_rows(directory: Path) -> list[dict]:
    """The rows with a real run time in the tail of log.jsonl."""
    rows = []
    with open(directory / "log.jsonl", "rb") as f:
        size = f.seek(0, os.SEEK_END)
        f.seek(max(0, size - FAST_LOG_TAIL_BYTES))
        for line in f.read().splitlines():
            if b'"run_s"' not in line:
                continue
            try:
                row = json.loads(line.decode("utf-8"))
            except ValueError:
                continue
            if isinstance(row, dict) and not (row.get("fp_hit") or row.get("stalled")):
                rows.append(row)
    return rows


def _fast_classify(directory: Path, rec: dict, kind: str, argv: list) -> None:
    """Mark `rec` fast when the history of this command predicts a short run."""
    fl = _sibling_mod("heavy_fastlane")
    if fl is None:
        return
    try:
        key = fl.shape_key(kind, _log_argv(argv), os.getcwd())
        pred = fl.predict_run_s(_fast_log_rows(directory), key)
    except Exception:
        return
    if pred is not None:
        rec["exp_run_s"] = pred  # the waiter back-off cap is 0.5% of this
    if fl.is_fast(pred):
        rec["fast"] = True
        rec["pred_run_s"] = pred


def _fast_split(held_ents: list) -> tuple[list, list]:
    """(regular, fast-lane) held entries. The fast one is outside every regular count, so the
    ceiling for regular jobs is what it was."""
    return ([e for e in held_ents if e[1].get("lane") != LANE_FAST],
            [e for e in held_ents if e[1].get("lane") == LANE_FAST])


def _fast_candidate(order: list, name: str, held_ents: list) -> bool:
    """Whether `name` is the first fast entry of the queue and the fast slot is free."""
    fl = _sibling_mod("heavy_fastlane")
    if fl is None or len(_fast_split(held_ents)[1]) >= fl.MAX_FAST_RUNNING:
        return False
    queued = fl.order_queue(order, lambda e: bool(e[1].get("fast")))
    return bool(queued and queued[0][1].get("fast") and queued[0][0].name == name)


def _fast_fits(hc, rec: dict, regular: list, fast_running: int, pr, dk) -> bool:
    """Whether the reserved slot may start `rec` now: disk busy known and below the gate, and, in
    dynamic mode, RAM and cores for one job more. False on any error."""
    try:
        fl = _sibling_mod("heavy_fastlane")
        busy = dk.get("busy_pct") if isinstance(dk, dict) else None
        try:
            gate = float(os.environ.get("NUCLEOS_HEAVY_DISK_BUSY_PCT", ""))
        except ValueError:
            gate = fl.GATING_DEFAULT
        if not fl.fast_slot_admissible(busy, gate, fast_running):
            return False
        if hc is None or hc.admission_mode() != "dynamic":
            return True
        n = max(1, len(regular))
        ok, _ = hc.dynamic_fit(
            n, pr, float("inf"), n + 1, True, disk=dk,
            held_pred_cores=hc.held_pred_cores(regular), head_cls=rec.get("cls"),
            reserved_mb=hc.held_reserved_mb(regular),
            head_pred_mem_mb=rec.get("pred_mem_mb"), head_pred_cores=rec.get("pred_cores"),
            suspended=hc.any_suspended(regular))
        return bool(ok)
    except Exception:
        return False


def _grant_followers(hc, directory: Path, order: list, held_n: int, held_w: int, dyn: bool,
                     pr: dict | None, dk: dict | None, held_ents: list | None = None,
                     view=None) -> int:
    """Called by the Mutex holder right after it admitted the head: admit the entries behind it,
    in queue order, for as long as they fit (static capacity, then dynamic_fit with the held
    count and probe updated for each grant, which also applies the disk rule). The first that does
    not fit stops the pass, so priority order is never skipped. The held record is written for
    the waiter, with its own pid and creation time, BEFORE its queue entry is removed; if the
    queue entry cannot be removed the held record is taken back, so the two never coexist. The
    waiter sees both on its next lock-free poll. Returns how many were granted."""
    if dyn and hc.any_suspended(held_ents):
        return 0  # the pressure guard froze a held job: nothing more is admitted
    if dyn and hc.settle_s() > 0:
        # Dynamic mode settles between every pair of admissions, and a follower is one: the head
        # alone is granted here (2026-11-29). With the window off (SETTLE_S=0) a batch still runs.
        return 0
    hw = _wait_mod()
    held_dir = directory / "held"
    limit = int(_env_float("NUCLEOS_HEAVY_BATCH_MAX", float(BATCH_MAX)))
    p = dict(pr) if isinstance(pr, dict) else pr
    n, w, granted = held_n, held_w, 0
    reserve = list(held_ents or [])  # (Path, rec) of what is held, grown with each grant
    me = os.getpid()
    sample_ts = None
    if isinstance(p, dict) and not os.environ.get("NUCLEOS_HEAVY_FAKE_PROBE"):
        try:  # the age of the sample the charged probe is written back under
            sample_ts = float(json.loads(
                (directory / "probe.json").read_text(encoding="utf-8"))["ts"])
        except (OSError, ValueError, KeyError, TypeError):
            sample_ts = None
    waiting = list(order[1:])  # the head is admitted: it waits no more
    for f, r in order[1:]:
        if granted >= limit:
            break
        try:
            wt = int(r.get("weight") or 1)
            fpid = int(r["pid"])
        except (TypeError, ValueError, KeyError):
            break
        hpath = held_dir / str(fpid)
        if fpid == me or hpath.exists() or w + wt > capacity():
            break
        if _lock_busy(directory, r):
            continue  # it cannot start: it moves to its lock's waiters on its own poll
        adm = None
        if dyn:
            try:
                ok, adm = hc.dynamic_fit(n, p, 0.0, hc.dynamic_max_jobs(p), True, disk=dk,
                                         held_pred_cores=hc.held_pred_cores(reserve),
                                         head_cls=r.get("cls"),
                                         suites_held=(view.suites_held(r, hc.held_suites(reserve))
                                                      if view else hc.held_suites(reserve)),
                                         reserved_mb=hc.held_reserved_mb(reserve),
                                         head_pred_mem_mb=r.get("pred_mem_mb"),
                                         head_pred_cores=r.get("pred_cores"),
                                         vip=_int_prio(r.get("prio")) == VIP_PRIO)
            except Exception:
                break
            if not ok:
                break
        frec = dict(r)
        frec.pop("adm", None)
        frec["grant"] = f.name  # the entry it replaces: the waiter recognises its own grant
        if view is not None and not view.admit(frec)[0]:
            break
        if adm:
            frec["adm"] = adm
        frec["admitted_at"] = time.time()
        try:
            _take_lock(directory, frec)
            if hw is not None:
                hw.retry_io(lambda: hpath.write_text(json.dumps(frec), encoding="utf-8"))
            else:
                hpath.write_text(json.dumps(frec), encoding="utf-8")
        except OSError:
            _drop_lock(directory, frec)
            try:
                hpath.unlink()
            except OSError:
                pass
            break
        try:
            _unlink(f)
        except FileNotFoundError:
            # The waiter is gone (reaped, or it left): nobody will claim this record.
            _drop_lock(directory, frec)
            try:
                _unlink(hpath)
            except OSError:
                pass
            continue
        except OSError:
            _drop_lock(directory, frec)
            try:
                _unlink(hpath)
            except OSError:
                pass
            break
        due = _note_admission(directory, waiting, f.name)
        waiting = [it for it in waiting if it[0].name != f.name]
        granted += 1
        n += 1
        reserve.append((hpath, frec))
        if view is not None:
            view.add_held(frec)
        w += wt
        if isinstance(p, dict):
            # The probe predates this grant: charge one job budget so a batch cannot admit
            # more than the machine had room for.
            if isinstance(p.get("avail_mb"), (int, float)):
                p["avail_mb"] = p["avail_mb"] - hc.JOB_BUDGET_MB
            if isinstance(p.get("busy_cores"), (int, float)):
                p["busy_cores"] = p["busy_cores"] + 1
        if due:
            break  # the oldest waiter is due: the rest of this order is stale
    if granted and sample_ts is not None and isinstance(p, dict):
        # The next head reads probe.json: hand it the charged figures, not the stale sample,
        # under the original timestamp so the sample still expires on schedule.
        _write_shared_probe(directory, p, sample_ts)
    return granted


# Why the queue head was refused, when a later waiter may still go ahead of it: it waits on a
# count (the full-suite cap) or on the disk, neither of which a job of another kind makes worse.
BYPASS_HEAD_WHY = frozenset({"suite_cap", "disk"})


def _bypass_candidate(hc, order: list, name: str) -> bool:
    """Whether the queue entry `name` is a non-suite entry of `order` behind a full-suite head: any
    such waiter may go ahead of a head held by the suite cap or the disk (each still passes its
    own dynamic_fit, and an earlier one that fits goes first, see _earlier_bypass_fits). A pure
    look at the queue listing, cheap enough for the lock-free poll. Never raises."""
    try:
        if not order or not hc.is_suite_class(order[0][1].get("cls")):
            return False  # a non-suite head is simply the head: nobody goes ahead of it
        for i, (f, r) in enumerate(order):
            if i > 0 and f.name == name:
                return not hc.is_suite_class(r.get("cls"))
    except Exception:
        pass
    return False


def _earlier_bypass_fits(hc, order: list, name: str, held_ents: list, pr, dk, since: float,
                         static_fit: bool) -> bool:
    """Whether a non-suite waiter queued before `name` (and behind the head) would itself be
    admitted now: it keeps priority, so `name` waits for its turn. Never raises; False on error."""
    try:
        recs = [r for _, r in held_ents]
        ceiling = hc.dynamic_max_jobs(pr)
        for f, r in order[1:]:
            if f.name == name:
                return False
            if hc.is_suite_class(r.get("cls")):
                continue
            ok, _adm = hc.dynamic_fit(
                len(recs), pr, since, ceiling, static_fit, disk=dk,
                held_pred_cores=hc.held_pred_cores(held_ents), head_cls=r.get("cls"),
                suites_held=hc.held_suites(held_ents),
                reserved_mb=hc.held_reserved_mb(held_ents),
                head_pred_mem_mb=r.get("pred_mem_mb"), head_pred_cores=r.get("pred_cores"),
                suspended=hc.any_suspended(held_ents))
            # The same reservation test it faces itself: never defer to a job that it refuses.
            if ok and not _head_reserved(hc, order, r, held_ents, pr, ceiling, static_fit,
                                         disk=dk):
                return True
    except Exception:
        pass
    return False


def _bypass_head(hc, order: list, held_ents: list, pr: dict | None, dk: dict | None,
                 since: float) -> tuple[int | None, list[str]]:
    """Recompute the head's own decision and say whether a waiter may go ahead of it:
    (head pid, []) when the head is refused ONLY for a reason in BYPASS_HEAD_WHY and would fit
    with those lifted, else (None, why-list) with the head's reasons. dynamic_fit returns at the
    suite cap or disk rule before it looks at RAM, cores or the settle window, so the head is
    asked again with the cap and disk lifted: a head that then still fails (ram, idle, settle,
    ceiling, suspended) keeps the strict order. Never raises."""
    try:
        head = order[0][1]
        recs = [r for _, r in held_ents]
        held_w = sum(int(r.get("weight") or 1) for r in recs)
        static_fit = held_w + int(head.get("weight") or 1) <= capacity()
        common = dict(
            held_pred_cores=hc.held_pred_cores(held_ents), head_cls=head.get("cls"),
            reserved_mb=hc.held_reserved_mb(held_ents),
            head_pred_mem_mb=head.get("pred_mem_mb"), head_pred_cores=head.get("pred_cores"),
            suspended=hc.any_suspended(held_ents),
            vip=_int_prio(head.get("prio")) == VIP_PRIO)
        ceiling = hc.dynamic_max_jobs(pr)
        ok, adm = hc.dynamic_fit(len(recs), pr, since, ceiling, static_fit, disk=dk,
                                 suites_held=hc.held_suites(held_ents), **common)
        if ok:
            return None, ["head_fits"]
        why = [str(w) for w in adm.get("why") or []]
        if not why or not set(why) <= BYPASS_HEAD_WHY:
            return None, why
        ok, adm = hc.dynamic_fit(len(recs), pr, since, ceiling, static_fit, disk=None,
                                 suites_held=0, **common)
        if not ok:
            return None, [str(w) for w in adm.get("why") or []]
        return int(head["pid"]), []
    except Exception:
        return None, ["head_unknown"]


def head_reserve_s() -> float:
    """NUCLEOS_HEAVY_HEAD_RESERVE_S, default 600: how long the queue head waits before it holds a
    reservation (see _head_reserved). Unlike _env_float, 0 is a value (it turns the reservation
    off); a negative or unparsable one falls back to the default."""
    try:
        v = float(os.environ.get("NUCLEOS_HEAVY_HEAD_RESERVE_S", ""))
        return v if v >= 0 else 600.0
    except ValueError:
        return 600.0


def _head_waited_s(order: list, now: float | None = None) -> float:
    """Seconds the queue head has waited, from the arrival stamp in its entry name (0.0 when it
    has none). Never raises."""
    try:
        ns = _epoch_ns(order[0][0])
        return max(0.0, (time.time() if now is None else now) - ns / 1e9) if ns else 0.0
    except Exception:
        return 0.0


def _head_reserved(hc, order: list, rec: dict, held_ents: list, pr: dict | None, ceiling: int,
                   static_fit: bool, now: float | None = None,
                   disk: dict | None = None) -> bool:
    """Whether the head's reservation refuses `rec`, a waiter about to go ahead of it. A head
    that waited NUCLEOS_HEAVY_HEAD_RESERVE_S or longer must still fit in full (its predicted RAM
    and cores, a job slot) once `rec` is admitted: without this, smaller jobs kept eating the
    room a big head was waiting for (it waited 30-45 min with RAM free, 2026-11-30). The suite cap
    and the disk are lifted for the head (that is why a bypass exists), the settle window is not
    asked (the bypasser's own admission would trip it). A head refused by the suite cap alone
    reserves nothing: it cannot start before a suite slot frees, and the room it would hold
    starved every other job (2026-12-28). Refused on any error: the strict order."""
    try:
        limit = head_reserve_s()
        if limit <= 0 or _head_waited_s(order, now) < limit:
            return False
        head = order[0][1]
        recs = [r for _, r in held_ents]
        byp_mem = rec.get("pred_mem_mb")
        byp_cores = rec.get("pred_cores")
        byp_mem = float(byp_mem) if isinstance(byp_mem, (int, float)) else 0.0
        byp_cores = float(byp_cores) if isinstance(byp_cores, (int, float)) else 0.0
        # Refused by the suite count alone: refused as things stand for `suite_cap`, and fits
        # once the cap is lifted (dynamic_fit returns at the cap before it looks at the room).
        common = dict(head_cls=head.get("cls"), head_pred_mem_mb=head.get("pred_mem_mb"),
                      head_pred_cores=head.get("pred_cores"))
        held_now = dict(held_pred_cores=hc.held_pred_cores(held_ents),
                        reserved_mb=hc.held_reserved_mb(held_ents))
        _, adm = hc.dynamic_fit(len(recs), pr, float("inf"), ceiling, static_fit, disk=disk,
                                suites_held=hc.held_suites(held_ents), **held_now, **common)
        if adm.get("why") == ["suite_cap"] and hc.dynamic_fit(
                len(recs), pr, float("inf"), ceiling, static_fit, suites_held=0,
                **held_now, **common)[0]:
            return False
        ok, adm = hc.dynamic_fit(
            len(recs) + 1, pr, float("inf"), ceiling, static_fit, disk=None,
            held_pred_cores=hc.held_pred_cores(held_ents) + byp_cores,
            suites_held=0, reserved_mb=hc.held_reserved_mb(held_ents) + byp_mem, **common)
        if not ok:
            return True
        # dynamic_fit asks the head for MIN_IDLE cores only; the reservation wants all of them.
        need = head.get("pred_cores")
        idle = adm.get("idle_eff")
        if isinstance(need, (int, float)) and isinstance(idle, (int, float)):
            lg = pr.get("logical") if isinstance(pr, dict) else None
            if isinstance(lg, (int, float)):
                need = min(float(need), float(lg))
            if idle < need:
                return True
        return False
    except Exception:
        return True


def _note_wait_why(directory: Path, qfile: Path, rec: dict, why: list) -> bool:
    """Write the refusal reasons into this waiter's own queue entry (`wait_why`), so status can
    say why it waits. Call under the Mutex, which every grant also holds: the entry cannot be
    taken and resurrected between the stat and the replace. The replacement keeps the entry's
    name and mtime (status reads the waiting age from it). The tmp lives outside queue/, where
    it would read as an entry, under a `.held-<pid>[.tag].tmp` name the stale-tmp sweep knows. False
    when nothing was written (a reader holding the file open on Windows: the next poll
    retries). Never raises."""
    tmp = Path(directory) / f".held-{os.getpid()}.why.tmp"
    created = False
    try:
        st = qfile.stat()
        created = True
        tmp.write_text(json.dumps(dict(rec, wait_why=list(why))), encoding="utf-8")
        os.utime(tmp, ns=(st.st_atime_ns, st.st_mtime_ns))
        os.replace(tmp, qfile)
        return True
    except OSError:
        if created:
            try:
                tmp.unlink()
            except OSError:
                pass
        return False


def acquire_token(directory: Path, rec: dict, wait_cap: float,
                  arrival_ns: int | None = None, light=None) -> tuple[bool, float]:
    """Queue, wait for the head position and room, then hold. Returns (admitted, waited_s).
    Not admitted means the wait cap expired, or `rec["bounced"]` (somebody else took the
    worktree lock it needs: wait for it again) or `rec["superseded"]`. The queue entry is gone
    from queue/ either way (when admitted it has become the holder file). Admission takes the
    lock of `rec["lock"]`, and may use the reserved fast slot (`rec["lane"] == "fast"`).

    `light`, when given, is tried while queued (first right after the static check fails, then
    every NUCLEOS_HEAVY_LIGHT_RETRY_S), always OUTSIDE the Mutex hold since it takes the Mutex
    itself. When it returns True the request is admitted WITHOUT a held/<pid> record: the
    caller's callable has registered the light run and tells the caller by its own side effect."""
    queue_dir, held_dir = directory / "queue", directory / "held"
    # A re-queue (pool slot handed back) must not carry the previous admission's record.
    rec.pop("adm", None)
    rec.pop("lane", None)
    me = os.getpid()
    poll = _env_float("NUCLEOS_HEAVY_POLL_S", 0.5)
    t0 = time.time()
    qfile = queue_dir / f"{_prio_tag(rec['prio'])}-{arrival_ns or time.time_ns()}-{me}"
    queued = False
    denials = DenialLog(directory)
    shadow = None
    dyn = False
    hc = None
    try:
        hc = _cost_mod()
        if hc is not None and hc.admission_mode() == "shadow":
            shadow = hc.Shadow(rec, directory)
        dyn = hc is not None and hc.admission_mode() == "dynamic"
    except Exception:
        shadow = None
        dyn = False
    admitted = False
    light_retry = _env_float("NUCLEOS_HEAVY_LIGHT_RETRY_S", 2.0)
    last_light = None
    hold = None  # disk busy % while the head is held by the disk rule, else None
    hw = _wait_mod()
    # Non-head waiters back off up to 0.5% of the command's estimate (rec["exp_run_s"], from the
    # broker's own run history); VIP, fast-lane and no-history waiters keep the 50 ms poll.
    bo_cap = (None if rec.get("fast") or _int_prio(rec.get("prio")) == VIP_PRIO
              else (hw.waiter_cap(rec.get("exp_run_s")) if hw is not None else None))
    bo = hw.WaiterBackoff(MUTEX_POLL_S, bo_cap) if hw is not None else None
    g = None
    own_torn = 0  # consecutive lock-free polls on which my own queue file did not parse
    last_why = None  # the refusal reasons last written into my queue entry
    try:
        with _WaitMutex(directory, wait_cap):
            queue_dir.mkdir(parents=True, exist_ok=True)
            held_dir.mkdir(parents=True, exist_ok=True)
            _sweep_held_tmp(directory)
            if _superseded(directory, qfile.name):
                rec["superseded"] = True
                return False, 0.0
            # The entry may have been written at enqueue (dedup) and granted since.
            if (g := _granted(held_dir, me, rec, qfile.name)) is not None:
                _take_grant(rec, g)
                admitted = True
                return True, 0.0
            qfile.write_text(json.dumps(rec), encoding="utf-8")
            queued = True
        last_pos = 1
        while True:
            position = 0
            cand = False  # first non-suite waiter behind a head the suite cap holds back
            fast = False  # first fast entry, with the reserved slot free
            if shadow is not None:
                shadow.tick()
            _lane_beat(directory, own=rec)
            # Lock-free look first: a waiter that is not the head, or a head that does not
            # fit, has nothing to write, so it must not take the Mutex (8+ waiters polling
            # through it convoyed). A torn or missing record only makes this look wrong; the
            # Mutex block below re-reads everything before any write.
            need = True
            lqueued = 0
            if bo is not None:
                try:
                    lorder = _queue_order(_entries(queue_dir, reap=False, alive=_alive_c),
                                          directory, _alive_c)
                    lnames = [f.name for f, _ in lorder]
                    lqueued = len(lnames)
                    lpos = lnames.index(qfile.name) + 1 if qfile.name in lnames else 0
                    if lpos:
                        own_torn = 0
                    if lpos == 0:
                        if not qfile.exists():
                            # Gone from the queue: admitted on my behalf by the Mutex holder
                            # (its batch grant) when my held record exists, else wiped state.
                            g = _granted(held_dir, me, rec, qfile.name)
                            if g is not None:
                                _take_grant(rec, g)
                                queued = False
                                admitted = True
                                return True, time.time() - t0
                            need = True
                        else:
                            # Present but unreadable: probably mid-write, so look again next
                            # poll; a few polls in a row mean it is corrupt, and the Mutex path
                            # below rewrites it.
                            own_torn += 1
                            need = own_torn > 3
                    elif lpos > 1:
                        # Only the bypass candidate looks further: it may be admitted ahead of
                        # a head held by the suite cap, so it decides on every poll.
                        cand = bool(dyn and hc is not None
                                    and _bypass_candidate(hc, lorder, qfile.name))
                        need = cand
                    elif shadow is None and not dyn:
                        lheld = sum(int(r.get("weight") or 1) for _, r in
                                    _fast_split(_entries(held_dir, reap=False,
                                                         alive=_alive_c))[0])
                        need = lheld + rec["weight"] <= capacity()
                    if lpos and rec.get("fast"):
                        fast = _fast_candidate(lorder, qfile.name,
                                               _entries(held_dir, reap=False, alive=_alive_c))
                        need = need or fast
                    if lpos and _lock_busy(directory, rec):
                        need = True  # move to the lock's waiters
                    if not need:
                        position = lpos
                        if position != 1:
                            hold = None
                except Exception:
                    need = True
            # Dynamic admission reads the live machine state OUTSIDE the Mutex (the probe may
            # sleep to prime its CPU sample). A fresh shared sample (probe.json) is reused by
            # anyone, so a new head decides on this very poll; only a waiter that was the head
            # on the previous poll takes a new one, and only when it may need it.
            pr, probed = (_poll_probe(hc, directory, last_pos <= 1 or cand or fast)
                          if dyn and need else (None, False))
            dk = (_disk_sample(hc, directory, force=lqueued > 1 or fast)
                  if probed or (fast and hc is not None) else None)
            if probed and pr is not None:
                _auto_snapshot(hc, directory, pr, dk)
            with (_WaitMutex(directory, wait_cap) if need else _NoMutex()) as mx:
              if need:
                q_ents = _entries(queue_dir, alive=_alive_c)
                all_held = _entries(held_dir, alive=_alive_c)
                held_ents, fast_ents = _fast_split(all_held)
                mx.mark("entries")
                order = _queue_order(q_ents, directory, _alive_c)
                view = _lanes(directory, q_ents, all_held)
                mx.mark("order")
                held_recs = [r for _, r in held_ents]
                held = sum(int(r.get("weight") or 1) for r in held_recs)
                names = [f.name for f, _ in order]
                position = names.index(qfile.name) + 1 if qfile.name in names else 0
                if position != 1:
                    # Only the head is held by the disk rule; a head that dropped off position 1
                    # must not keep showing the disk reason on the wait line.
                    hold = None
                # Re-checked on the order read under the Mutex (the lock-free one may be stale).
                bypass_pos = bool(cand and dyn and position > 1
                                  and _bypass_candidate(hc, order, qfile.name))
                if position == 0 and (g := _granted(held_dir, me, rec, qfile.name)) is not None:
                    # Admitted on my behalf (batch grant) and the lock-free look could not read
                    # my held record: re-queueing would double the claim.
                    _take_grant(rec, g)
                    queued = False
                    admitted = True
                    return True, time.time() - t0
                if _superseded(directory, qfile.name):
                    rec["superseded"] = True
                    return False, time.time() - t0
                if position and _lock_busy(directory, rec):
                    _to_waiters(directory, rec, qfile)
                    queued = False
                    rec["bounced"] = True
                    return False, time.time() - t0
                fast = bool(rec.get("fast") and _fast_candidate(order, qfile.name, all_held))
                regular_turn = position == 1 or bypass_pos
                if position == 0:
                    # Our own entry vanished (state wiped): put it back and carry on.
                    qfile.parent.mkdir(parents=True, exist_ok=True)
                    held_dir.mkdir(parents=True, exist_ok=True)
                    qfile.write_text(json.dumps(rec), encoding="utf-8")
                elif regular_turn or fast:
                    static_fit = held + rec["weight"] <= capacity()
                    if shadow is not None and regular_turn:
                        shadow.observe(held_recs, static_fit)
                    fit = static_fit
                    bp, blocked, why_now, res_adm = None, False, None, None
                    if not regular_turn or (dyn and not probed):
                        # Only the fast slot is open to it, or it just reached the head and
                        # has no fresh probe yet (decide on the next poll).
                        fit = False
                    elif dyn:
                        adm = None
                        try:
                            try:
                                since = time.time() - max(f.stat().st_mtime for f, _ in held_ents)
                            except (OSError, ValueError):
                                since = float("inf")
                            # Held records at weight 1 are past their compile (test phase):
                            # their predicted share is no longer pending.
                            # Pending cores and RAM of what is already held are reserved in full
                            # (factor 1.0, summed with the probe's busy; fading over RAMP_S):
                            # 8 jobs once got in within 22 s on a probe that still showed their
                            # room as free (2026-11-29). NUCLEOS_HEAVY_PRED_CORES_FACTOR tunes it.
                            if bypass_pos:
                                # Ahead of the head only when the head waits on the suite cap
                                # or the disk alone (its own refusal is recomputed here).
                                bp, bp_why = _bypass_head(hc, order, held_ents, pr, dk, since)
                                blocked = bp is None
                                if blocked:
                                    why_now = ["behind_head"] + bp_why
                                elif _earlier_bypass_fits(hc, order, qfile.name, held_ents, pr,
                                                          dk, since, static_fit):
                                    # An earlier non-suite waiter fits: it goes first.
                                    bp, blocked = None, True
                                    why_now = ["behind_earlier_bypass"]
                                elif _head_reserved(hc, order, rec, held_ents, pr,
                                                    hc.dynamic_max_jobs(pr), static_fit,
                                                    disk=dk):
                                    # The head waited long enough to hold a reservation and
                                    # this waiter would eat into it: recorded as a denial.
                                    resv = bp
                                    bp, blocked = None, True
                                    why_now = ["behind_head", "head_reserve"]
                                    res_adm = {"mode": "dynamic", "rule": "head_reserve",
                                               "held_n": len(held_recs),
                                               "why": ["head_reserve"], "reserved_for": resv}
                            if blocked:
                                fit, adm = False, res_adm
                            else:
                                held_pred = hc.held_pred_cores(held_ents)
                                fit, adm = hc.dynamic_fit(
                                    len(held_recs), pr, since, hc.dynamic_max_jobs(pr),
                                    static_fit, disk=dk, held_pred_cores=held_pred,
                                    head_cls=rec.get("cls"),
                                    suites_held=(view.suites_held(rec, hc.held_suites(held_ents))
                                                 if view else hc.held_suites(held_ents)),
                                    reserved_mb=hc.held_reserved_mb(held_ents),
                                    head_pred_mem_mb=rec.get("pred_mem_mb"),
                                    head_pred_cores=rec.get("pred_cores"),
                                    suspended=hc.any_suspended(held_ents),
                                    vip=_int_prio(rec.get("prio")) == VIP_PRIO)
                                if bp is not None and isinstance(adm, dict):
                                    adm["bypass_of"] = bp  # the head this admission went ahead of
                                if (not fit and position == 1 and isinstance(adm, dict)
                                        and adm.get("rule") != "suite_cap"
                                        and 0 < head_reserve_s() <= _head_waited_s(order)):
                                    # This head holds a reservation: say so in its denial.
                                    adm["head_reserve_s"] = round(_head_waited_s(order))
                        except Exception:
                            fit, adm = (False, None) if bypass_pos else (static_fit, None)
                        # Why the head is waiting, for the queued line below.
                        hold = None
                        if not fit and adm and adm.get("rule") == "disk":
                            hold = adm.get("disk_busy_pct")
                        elif not fit and adm and adm.get("rule") == "suite_cap":
                            hold = f"suite cap {adm.get('suites_held')}/{adm.get('suite_cap')}"
                        elif not fit and adm and adm.get("rule") == "suspended":
                            hold = "a held job is suspended (memory pressure)"
                        if not fit and why_now is None and adm:
                            why_now = [str(w) for w in adm.get("why") or []]
                        if why_now is not None and why_now != last_why:
                            if _note_wait_why(directory, qfile, rec, why_now):
                                last_why = why_now
                        if fit and adm:
                            rec["adm"] = adm
                        if not fit and adm:
                            try:
                                denials.note(rec.get("cls"), adm)
                            except Exception:
                                pass
                    if fit and view is not None:  # the tree-lane reservation gates last
                        try:
                            fit, lane_why = view.admit(rec)
                        except Exception:
                            pass  # fail-open: `fit` stays True
                        if not fit:
                            rec.pop("adm", None)
                            hold = lane_why
                            if [lane_why] != last_why and _note_wait_why(
                                    directory, qfile, rec, [lane_why]):
                                last_why = [lane_why]
                    if (not fit and fast and (probed or not dyn)
                            and _fast_fits(hc, rec, held_ents, len(fast_ents), pr, dk)):
                        fit, hold = True, None
                        rec["lane"] = LANE_FAST
                    mx.mark("decision")
                    if fit:
                        rec["admitted_at"] = time.time()
                        _take_lock(directory, rec)
                        (held_dir / str(me)).write_text(json.dumps(rec), encoding="utf-8")
                        try:
                            _unlink(qfile)
                        except FileNotFoundError:
                            pass
                        except OSError:
                            # The queue record is still open in a lock-free reader. Granting
                            # now would leave a held record AND a queue entry (a double
                            # claim), so take the held record back and try on the next poll.
                            try:
                                _unlink(held_dir / str(me))
                            except OSError:
                                pass
                            _drop_lock(directory, rec)
                            rec.pop("lane", None)
                            fit = False
                        if fit:
                            mx.mark("write")
                            queued = False
                            admitted = True
                            try:
                                # The fast lane is its own slot: it passes nobody.
                                due = (rec.get("lane") != LANE_FAST
                                       and _note_admission(directory, order, qfile.name, _alive_c))
                                # order[1:] is not behind a bypassing or fast-lane waiter
                                if not due and not bypass_pos and rec.get("lane") != LANE_FAST:
                                    if view is not None:
                                        view.add_held(rec)
                                    _grant_followers(
                                        hc, directory, order, len(held_recs) + 1,
                                        held + int(rec["weight"]), dyn and probed, pr, dk,
                                        list(held_ents) + [(held_dir / str(me), rec)], view)
                            except Exception:
                                pass  # the head is admitted either way
                            mx.mark("batch")
                            return True, time.time() - t0
            if bo is not None and 0 < position < last_pos:
                bo.reset()  # moved up the queue: look again soon
            last_pos = position
            if light is not None and (last_light is None
                                      or time.monotonic() - last_light >= light_retry):
                last_light = time.monotonic()
                try:
                    got_light = bool(light())
                except Exception:
                    got_light = False
                if got_light:
                    try:
                        _unlink(qfile)
                    except OSError:
                        pass
                    if _granted(held_dir, me, rec, qfile.name) is not None:
                        try:
                            _unlink(held_dir / str(me))  # granted too, in the same instant
                        except OSError:
                            pass
                        _drop_lock(directory, rec)
                    queued = False
                    admitted = True
                    return True, time.time() - t0
            now = time.time()
            if now - t0 >= wait_cap:
                # Leave under the Mutex: a holder's batch grant also runs under it, so either
                # it already wrote my held record (I am admitted after all) or it never will.
                try:
                    with Mutex(directory):
                        g = _granted(held_dir, me, rec, qfile.name)
                        if g is None:
                            _unlink(qfile)
                            queued = False
                except FileNotFoundError:
                    queued = False
                except Exception:
                    # The Mutex could not be taken. A grant may still have landed just now:
                    # removing my queue entry is the atomic test (a granter that finds it gone
                    # takes its held record back, one that already removed it left the record).
                    g = None
                    try:
                        _unlink(qfile)
                        queued = False
                    except FileNotFoundError:
                        queued = False
                        g = _granted(held_dir, me, rec, qfile.name)
                    except OSError:
                        g = _granted(held_dir, me, rec, qfile.name)
                if g is not None:
                    _take_grant(rec, g)
                    queued = False
                    admitted = True
                    return True, time.time() - t0
                sys.stderr.write(
                    f"heavy: QUEUE TIMEOUT (exit {EXIT_QUEUE_TIMEOUT}, infra, retryable, not a build or "
                    f"test failure): in queue for {int(now - t0)}s (position {position}); nothing was "
                    "compiled - try again, re-run with the Bash tool timeout set to 600000\n")
                return False, now - t0
            NOTICE.queued(_queued_line(position, hold))
            time.sleep(bo.next(head=position <= 1 or cand or fast) if bo is not None else poll)
    finally:
        if queued:
            try:
                _unlink(qfile)
            except OSError:
                pass
        if shadow is not None:
            shadow.finish(admitted)


def release_token(directory: Path) -> None:
    try:
        _unlink((directory / "held" / str(os.getpid())))
    except OSError:
        pass


def _sweep_held_tmp(directory: Path) -> None:
    """Unlink `.held-<pid>.tmp` files whose pid is dead. Called under the Mutex: the only writer
    of these files is `drop_token_weight`, which holds it, so only a broker killed mid-write
    leaves one. No age test, because `drop_token_weight` utimes the tmp to the held record's
    mtime; a live pid (possibly an old broker, or a reused pid) keeps its tmp. Never raises."""
    try:
        for p in Path(directory).glob(".held-*.tmp"):
            try:
                # `.held-<pid>.tmp` (drop) or `.held-<pid>.<tag>.tmp` (own-record updates).
                pid = int(p.name[len(".held-"):-len(".tmp")].split(".")[0])
            except ValueError:
                continue
            try:
                if is_alive(pid):
                    continue
                p.unlink()
            except OSError:
                pass
    except Exception:
        pass


def drop_token_weight(directory: Path, me_ctime) -> bool:
    """Lower this process's own `held/<pid>` record to weight 1 (the test phase of a cargo run:
    the compile is over, only the test binary runs). Never creates a record: it needs the one
    this very process wrote (same pid and creation time) with a weight above 1, so a drop that
    finds the record already gone does not recreate it. `release_token` unlinks outside the
    Mutex, so a drop that read the record just before the unlink could in theory write it back;
    that window is bounded by run_child's 5 s join of the watcher, and such a ghost is reaped
    by `_entries` once this pid exits. The replacement is written outside `held/` (every file
    there is read as a record), given the original's mtime/atime (the record has no "acquired",
    so status and heavy_watch take the run's age from the file time), and moved over it under
    the Mutex; the replace is retried once after 0.2 s (Windows readers can block it). Never
    raises; False when nothing was changed."""
    tmp = Path(directory) / f".held-{os.getpid()}.tmp"
    try:
        with Mutex(directory, 2.0):
            path = Path(directory) / "held" / str(os.getpid())
            rec = json.loads(path.read_text(encoding="utf-8"))
            if rec.get("pid") != os.getpid() or rec.get("ctime") != me_ctime:
                return False
            if int(rec.get("weight") or 1) <= 1:
                return False
            rec["weight"] = 1
            tmp.write_text(json.dumps(rec), encoding="utf-8")
            # Held records carry no "acquired": status and heavy_watch read a run's age from the
            # file's mtime, so the replacement keeps the original's times.
            st = path.stat()
            os.utime(tmp, ns=(st.st_atime_ns, st.st_mtime_ns))
            try:
                os.replace(tmp, path)
            except OSError:
                # Windows: a reader (status/heavy_watch) holding the file open refuses the
                # replace. The callback fires once, so retry once before giving up.
                for _ in range(10):
                    time.sleep(0.2)
                    try:
                        os.replace(tmp, path)
                        break
                    except OSError:
                        continue
                else:
                    os.replace(tmp, path)
            return True
    except BaseException as exc:
        try:
            tmp.unlink()
        except OSError:
            pass
        if not isinstance(exc, Exception):
            raise
        return False


_FMT_LIGHT_ENTRY = {"n": 0, "mem_mb": 300.0, "run_s": 10.0, "cores": 1.0, "light": True}


def try_light_lane(directory: Path, rec: dict, argv: list[str], verdict, kind: str,
                   warm: bool) -> bool:
    """Start a proven-small class without a token while the budget is full. On True the run
    is registered in `light/<pid>` (counted against NUCLEOS_HEAVY_LIGHT_MAX, or
    NUCLEOS_HEAVY_LIGHT_TOOL_MAX for a static go/npx entry; reaped like any holder) and the
    caller must `release_light` when it ends. Never raises: any doubt is False,
    which leaves the request in the ordinary queue. The light lane is not disk-gated: it only
    runs proven-small, non-build classes, which write little."""
    try:
        # `cargo fmt` is the one cargo command admitted: it needs no target dir (it leases no
        # slot) and runs a few seconds, but behind suites it timed out leaf agents on the token.
        fmt = _cargo_subcommand(argv) == "fmt"
        if warm or (not fmt and (kind == "cargo" or _is_cargo(argv))):
            return False
        if not fmt and verdict is not None and getattr(verdict, "kind", None) == "cargo":
            return False
        hc = _cost_mod()
        cls = rec.get("cls")
        if hc is None or not hc.light_enabled() or not isinstance(cls, str) or not cls:
            return False
        if not fmt and cls.split("|", 1)[0] == "cargo":
            return False
        entry = hc.light_entry(hc.load_light(directory), cls)
        if entry is None and fmt:
            entry = dict(_FMT_LIGHT_ENTRY)  # nothing learned yet: rustfmt is small by nature
        # go/npx with no qualifying learned entry: a static one, under its own cap (tool runs).
        tool = entry is None and not fmt and hc.tool_light_entry(cls) is not None
        if tool:
            entry = hc.tool_light_entry(cls)
        if entry is None:
            return False
        p = hc.probe()
        if p.get("busy_cores") is None:
            # busy_cores is a difference of two samples; a fresh process has one.
            time.sleep(hc.PRIME_S)
            p = hc.probe()
        if not hc.light_fits(entry, p)[0]:
            return False
        light_dir = directory / "light"
        with Mutex(directory):
            light_dir.mkdir(parents=True, exist_ok=True)
            runs = _entries(light_dir)
            n_tool = sum(1 for _, r in runs if r.get("tool"))
            if (n_tool >= hc.light_tool_max() if tool
                    else len(runs) - n_tool >= hc.light_max()):
                return False
            (light_dir / str(os.getpid())).write_text(
                json.dumps({"pid": os.getpid(), "ctime": rec.get("ctime"), "cls": cls,
                            "tool": tool}),
                encoding="utf-8")
        return True
    except Exception:
        return False


def release_light(directory: Path) -> None:
    try:
        (directory / "light" / str(os.getpid())).unlink()
    except Exception:
        pass  # no record, or no state dir yet: nothing to give back


# ------------------------------------------------------------------- worktree lock


def worktree_root(argv: list[str] | None = None) -> str:
    """`git rev-parse --show-toplevel` of the cwd; the cwd itself when git cannot say.

    A cargo argv carrying `--manifest-path <p>` names the tree it builds, whatever the cwd is
    (the main checkout checking a `.claude/worktrees/X` tree): the root is then the git
    toplevel of `<p>`'s directory, else that directory. A relative path resolves against the
    real cwd."""
    base = None
    try:
        manifests = _flag_values(_cargo_args(argv), "--manifest-path") if argv else []
        if manifests:
            d = Path(os.getcwd(), manifests[-1]).parent
            if d.is_dir():
                base = str(d)
    except Exception:
        base = None
    try:
        cmd = ["git"] + (["-C", base] if base else []) + ["rev-parse", "--show-toplevel"]
        out = subprocess.run(cmd, capture_output=True, text=True, timeout=20)
        top = out.stdout.strip()
        if out.returncode == 0 and top:
            return os.path.normpath(top)
    except Exception:
        pass
    return os.path.normpath(base) if base else os.getcwd()


def worktree_hash(path: str) -> str:
    norm = os.path.normcase(os.path.normpath(path)).lower().replace("\\", "/")
    return hashlib.sha256(norm.encode("utf-8")).hexdigest()[:16]


def _lock_paths(directory: Path, h: str) -> tuple[Path, Path]:
    wt = directory / "wt"
    return wt / f"{h}.lock", wt / f"{h}.waiters"


def _leave_waiters(wfile: Path, wdir: Path) -> None:
    """Drop our waiter file and the waiters dir if now empty. Call under the Mutex: a
    peer's mkdir+write happens under it too."""
    try:
        _unlink(wfile)
    except OSError:
        pass
    try:
        wdir.rmdir()
    except OSError:
        pass


def _read_lock(lock: Path, alive=None) -> dict | None:
    """The live holder's record, or None (a dead holder's file is removed)."""
    try:
        rec = json.loads(lock.read_text(encoding="utf-8"))
        pid = rec["pid"]
    except (OSError, ValueError, KeyError, TypeError):
        return None
    if not (alive or is_alive)(pid, rec.get("ctime")) or _legacy_reused(pid, rec, lock):
        try:
            _unlink(lock)
        except OSError:
            pass
        return None
    return rec


def _reap_dead_locks_held(directory: Path) -> list[str]:
    """Remove every worktree lock whose holder is dead; returns their hashes. Call under the
    Mutex. A gate killed on timeout dies hard (its process tree is terminated), so its release
    path never runs and the lock would otherwise wait for the throttled sweep."""
    wt = directory / "wt"
    try:
        locks = sorted(wt.glob("*.lock"))
    except OSError:
        return []
    reaped = []
    for lock in locks:
        _read_lock(lock)
        if not lock.exists():
            reaped.append(lock.name[: -len(".lock")])
    return reaped


def reap_dead_locks(directory: Path, timeout: float = 2.0) -> list[str]:
    """`_reap_dead_locks_held` under the Mutex; [] when the Mutex stays busy."""
    try:
        with Mutex(Path(directory), timeout):
            return _reap_dead_locks_held(Path(directory))
    except (TimeoutError, OSError):
        return []


def acquire_lock(directory: Path, h: str, rec: dict, wait_cap: float,
                 fail_on_hold: bool = False, *,
                 why: dict | None = None,
                 arrival_ns: int | None = None) -> tuple[bool, float, int]:
    """Take the worktree lock, waiting in `<hash>.waiters` by (priority, arrival). Holds no
    token while it waits. Returns (acquired, waited_s, arrival_ns).

    A `rec` with a "lock" key only WAITS: once the lock is free and it is first, its entry moves
    to queue/ and True means "go queue for a token"; admission is what takes the lock. Such a
    wait may also end with `waited_on` = superseded.

    `fail_on_hold` gives up at once when the holder is a `hold-worktree` session (a gate):
    it keeps the tree for its whole run, 30-50 min here, so an agent capped at 540 s can
    only wait nine minutes and leave with nothing (52 such exits in four days, 2026-10-06).
    It applies only to a finite `wait_cap`: with no deadline the gate is simply waited out.

    `why`, when given, receives `waited_on` on a refusal: gate | estimate | lock."""
    fail_fast = fail_on_hold and wait_cap != float("inf")
    lock, wdir = _lock_paths(directory, h)
    me = os.getpid()
    poll = _env_float("NUCLEOS_HEAVY_POLL_S", 0.5)
    t0 = time.time()
    arrival = arrival_ns or time.time_ns()
    at_admission = bool(rec.get("lock"))
    wfile = wdir / f"{_prio_tag(rec['prio'])}-{arrival}-{me}"
    mine = (int(rec["prio"]), arrival)
    queued = False
    queued_reaped = False
    last_holder = None
    est = None
    est_key = None
    hw = _wait_mod()
    bo = hw.Backoff(poll * 0.4, poll * 2.0) if hw is not None else None
    torn = 0  # consecutive polls on which the lock file existed but did not parse

    def est_for(h):
        # The estimate is only valid for the holder it was computed for.
        return est if h is not None and (h.get("pid"), h.get("acquired")) == est_key else None

    try:
        while True:
            _lane_beat(directory, own=rec)
            # Read the history OUTSIDE the broker-wide Mutex: log.jsonl can be large and every
            # other broker call waits on that Mutex. A raw peek (no liveness reap) is enough
            # to key the estimate; the holder is re-read under the Mutex and trusted there.
            try:
                peek = json.loads(lock.read_text(encoding="utf-8"))
            except (OSError, ValueError):
                peek = None
            if isinstance(peek, dict):
                pkey = (peek.get("pid"), peek.get("acquired"))
                if pkey != est_key:
                    est_key = pkey
                    est = _holder_estimate(directory, peek)
            # Lock-free look first: behind a live holder that is not us, a queued waiter has
            # nothing to write. Everything that mutates (grant, enqueue, reap, a refusal that
            # leaves the queue) re-reads the holder and the waiters under the Mutex.
            need = True
            if bo is not None and queued:
                try:
                    if isinstance(peek, dict):
                        torn = 0
                        if _alive_c(peek.get("pid"), peek.get("ctime")) and peek.get("pid") != me:
                            need = not wfile.exists()
                            if fail_fast and not need:
                                rem = wait_cap - (time.time() - t0)
                                e = est_for(peek)
                                need = bool(peek.get("hold")) or bool(
                                    not (peek.get("warm") or peek.get("agent") == "warm")
                                    and e is not None and e > rem)
                            if not need:
                                last_holder = peek
                    elif lock.exists() and torn < 3:
                        torn += 1  # probably mid-write: look again next poll, grant nothing
                        need = False
                except Exception:
                    need = True
            with (_WaitMutex(directory, wait_cap) if need else _NoMutex()) as mx:
                if need:
                    wdir.mkdir(parents=True, exist_ok=True)
                    if not queued_reaped:
                        _reap_dead_locks_held(directory)
                        queued_reaped = True
                    holder = _read_lock(lock, _alive_c)
                    mx.mark("holder")
                    if at_admission and _superseded(directory, wfile.name):
                        _leave_waiters(wfile, wdir)
                        queued = False
                        if why is not None:
                            why["waited_on"] = "superseded"
                        return False, time.time() - t0, arrival
                    if at_admission and holder is not None and holder.get("pid") == me:
                        _leave_waiters(wfile, wdir)
                        queued = False
                        return True, time.time() - t0, arrival
                    if holder is not None and holder.get("pid") == me:
                        # Handed over by the previous holder on its release.
                        lock.write_text(json.dumps(dict(rec, acquired=time.time())),
                                        encoding="utf-8")
                        _leave_waiters(wfile, wdir)
                        queued = False
                        return True, time.time() - t0, arrival
                    if holder is not None:
                        last_holder = holder
                    if holder is not None and holder.get("hold") and fail_fast:
                        sys.stderr.write(
                            f"heavy: this worktree is held by a gate run "
                            f"({_holder_line(holder, est_for(holder))}); nothing was compiled. A gate keeps its "
                            "worktree until it ends - wait for it to finish rather than retrying, "
                            "and run nothing heavy here meanwhile.\n")
                        _leave_waiters(wfile, wdir)
                        queued = False
                        if why is not None:
                            why["waited_on"] = "gate"
                        return False, time.time() - t0, arrival
                    remaining = wait_cap - (time.time() - t0)
                    if (fail_fast and holder is not None
                            and not (holder.get("warm") or holder.get("agent") == "warm")
                            and est_for(holder) is not None and est_for(holder) > remaining):
                        # The log says the holder outlasts this call's whole wait: waiting only
                        # ends in the same exit 75, minutes later.
                        sys.stderr.write(
                            f"heavy: this worktree is held by {_holder_line(holder, est_for(holder))}; it will "
                            f"not be free within this call's {int(remaining)}s wait - nothing was "
                            "compiled. Wait for it to finish rather than retrying.\n")
                        _leave_waiters(wfile, wdir)
                        queued = False
                        if why is not None:
                            why["waited_on"] = "estimate"
                        return False, time.time() - t0, arrival
                    if holder is None:
                        ahead = [f for f, _ in _entries(wdir, alive=_alive_c)
                                 if f.name != wfile.name and _wkey_aged(f) < _wkey_aged(wfile)]
                        if not ahead:
                            if at_admission:
                                qdir = directory / "queue"
                                qdir.mkdir(parents=True, exist_ok=True)
                                (qdir / wfile.name).write_text(json.dumps(rec),
                                                               encoding="utf-8")
                            else:
                                lock.write_text(json.dumps(dict(rec, acquired=time.time())),
                                                encoding="utf-8")
                            _leave_waiters(wfile, wdir)
                            queued = False
                            return True, time.time() - t0, arrival
                    if not queued or not wfile.exists():
                        wdir.mkdir(parents=True, exist_ok=True)
                        wfile.write_text(json.dumps(rec), encoding="utf-8")
                        queued = True
                        if at_admission:
                            try:
                                _unlink(directory / "queue" / wfile.name)
                            except OSError:
                                pass
            now = time.time()
            if now - t0 >= wait_cap:
                sys.stderr.write(
                    f"heavy: QUEUE TIMEOUT (exit {EXIT_QUEUE_TIMEOUT}, not a build or test "
                    f"failure): waited {int(now - t0)}s for the worktree lock; nothing was "
                    "compiled - try again, re-run with the Bash tool timeout set to 600000"
                    + (f" (held by {_holder_line(last_holder, est_for(last_holder))})"
                       if last_holder else "")
                    + "\n")
                try:
                    with Mutex(directory):
                        _leave_waiters(wfile, wdir)
                    queued = False
                except Exception:
                    pass
                if why is not None:
                    why["waited_on"] = "lock"
                return False, now - t0, arrival
            NOTICE.queued(
                "heavy: queued, waiting for the worktree lock"
                + (f" (held by {_holder_line(last_holder, est_for(last_holder))})"
                   if last_holder else "")
                + "\n")
            time.sleep(bo.next() if bo is not None else poll)
    finally:
        if queued:
            try:
                with Mutex(directory):
                    _leave_waiters(wfile, wdir)
            except Exception:
                try:
                    _unlink(wfile)
                except OSError:
                    pass


def release_lock(directory: Path, h: str):
    """Release, handing the lock straight to the first waiter, unless that waiter takes it at
    admission (it is only woken). Returns (pid, ctime, will_ask_token) of the successor, or
    None."""
    lock, wdir = _lock_paths(directory, h)
    with Mutex(directory):
        try:
            cur = json.loads(lock.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            return None
        if cur.get("pid") != os.getpid():
            return None
        try:
            _unlink(lock)
        except OSError:
            pass
        now_ns = time.time_ns()
        waiting = sorted(_entries(wdir), key=lambda it: _wkey_aged(it[0], now_ns))
        if not waiting:
            return None
        f, wrec = waiting[0]
        if wrec.get("lock"):
            return wrec["pid"], wrec.get("ctime"), True
        wrec = dict(wrec, start=time.strftime("%Y-%m-%dT%H:%M:%S%z"),
                    acquired=time.time())
        lock.write_text(json.dumps(wrec), encoding="utf-8")
        try:
            _unlink(f)
        except OSError:
            pass
        return wrec["pid"], wrec.get("ctime"), not wrec.get("hold")


def await_successor(directory: Path, succ, limit: float | None = None) -> None:
    """Keep the token until the lock's new owner is in the machine queue (or holds a token),
    so a request that was already queued cannot slip in between the two. The wait is bounded
    (NUCLEOS_HEAVY_SUCCESSOR_WAIT_S, default 10 s): a successor on a loaded machine can need
    more than the old 2 s to wake, poll and enqueue, and a shorter bound let an already-queued
    lower-priority request take the token first (ticket #648)."""
    if not succ or not succ[2]:
        return
    pid, ctime, _ = succ
    if limit is None:
        limit = _env_float("NUCLEOS_HEAVY_SUCCESSOR_WAIT_S", 10.0)
    end = time.time() + limit
    queue_dir = directory / "queue"
    while time.time() < end:
        try:
            if any(p.name.endswith(f"-{pid}") for p in queue_dir.iterdir()):
                return
        except OSError:
            pass
        if (directory / "held" / str(pid)).exists() or not is_alive(pid, ctime):
            return
        time.sleep(0.02)


def _sweep_progress(directory: Path) -> int:
    pdir = directory / "progress"
    try:
        files = list(pdir.iterdir())
    except OSError:
        return 0
    removed = 0
    now = time.time()
    for f in files:
        try:
            age = now - f.stat().st_mtime
            if f.name.endswith(".tmp"):
                drop = age > TMP_STALE_S
            else:
                try:
                    rec = json.loads(f.read_text(encoding="utf-8"))
                    if not isinstance(rec, dict):
                        raise ValueError("not an object")
                except (OSError, ValueError):
                    drop = age > TMP_STALE_S
                else:
                    pid = rec.get("pid")
                    if pid is None:
                        try:
                            pid = int(f.name)
                        except ValueError:
                            pid = None
                    ctime = rec.get("ctime")
                    if pid is None:
                        drop = age > TMP_STALE_S
                    else:
                        drop = (not is_alive(pid, ctime)
                                or (ctime is None and age > PROGRESS_LEGACY_STALE_S))
            if drop:
                f.unlink()
                removed += 1
        except OSError:
            pass
    return removed


def _old_files(directory: Path, pattern: str, max_age_s: float) -> list[Path]:
    """Files in `directory` matching `pattern` whose mtime is older than `max_age_s`."""
    now = time.time()
    found: list[Path] = []
    try:
        for f in directory.glob(pattern):
            try:
                if f.is_file() and now - f.stat().st_mtime > max_age_s:
                    found.append(f)
            except OSError:
                pass
    except OSError:
        pass
    return found


def _sweep_old(directory: Path, pattern: str, max_age_s: float) -> int:
    """Unlink the files `_old_files` finds, tolerating a racing writer or reaper."""
    removed = 0
    for f in _old_files(directory, pattern, max_age_s):
        try:
            f.unlink()
            removed += 1
        except (FileNotFoundError, PermissionError):
            pass
        except OSError:
            pass
    return removed


def sweep(directory: Path, timeout: float = MUTEX_WAIT_S) -> dict:
    """Collect dead broker state under the Mutex: lock files of dead holders, empty or
    all-dead waiter dirs, progress files whose writer is gone, `*.tmp` leftovers of a writer
    that died between write and rename (state root and target-slots/), and failfirst/ and td/
    records past RECORD_RETENTION_S (both are caches: a missing record means no history).
    Returns the counts."""
    directory = Path(directory)
    counts = {"locks": 0, "waiters": 0, "progress": 0, "tmp": 0, "records": 0}
    with Mutex(directory, timeout):
        wt = directory / "wt"
        try:
            lock_files = sorted(wt.glob("*.lock"))
            waiter_dirs = sorted(p for p in wt.glob("*.waiters") if p.is_dir())
        except OSError:
            lock_files, waiter_dirs = [], []
        for lock in lock_files:
            _read_lock(lock)
            if not lock.exists():
                counts["locks"] += 1
        for wdir in waiter_dirs:
            if _entries(wdir):
                continue
            try:
                wdir.rmdir()
                counts["waiters"] += 1
            except OSError:
                pass
        counts["progress"] = _sweep_progress(directory)
        for tmp_dir in (directory, directory / "target-slots"):
            counts["tmp"] += _sweep_old(tmp_dir, "*.tmp", TMP_STALE_S)
        for rec_dir in ("failfirst", "td"):
            counts["records"] += _sweep_old(directory / rec_dir, "*.json", RECORD_RETENTION_S)
    return counts


def _warm_evict(directory: Path, floor: bool) -> None:
    """Warm-dir eviction (scripts/heavy_warm_evict.py): `floor` runs the disk-floor pass now,
    else the throttled detached pass. Outside the Mutex, fail-open, silent."""
    try:
        sys.path.insert(0, str(Path(__file__).resolve().parent))
        import heavy_warm_evict as we  # type: ignore

        if floor:
            we.floor_pass(directory, _dev_home(), is_alive)
        else:
            we.maybe_spawn_pass(directory, _dev_home())
    except Exception:
        pass


def maybe_sweep(directory: Path) -> None:
    """Throttled sweep after a broker run: at most once per SWEEP_EVERY_S (the stamp), a
    short Mutex wait, silent, and never when the broker is bypassed."""
    try:
        if os.environ.get("NUCLEOS_HEAVY") == "0":
            return
        directory = Path(directory)
        _warm_evict(directory, False)
        stamp = directory / SWEEP_STAMP
        try:
            if time.time() - stamp.stat().st_mtime < SWEEP_EVERY_S:
                return
        except OSError:
            pass
        stamp.parent.mkdir(parents=True, exist_ok=True)
        stamp.touch()
        try:
            sweep(directory, 2.0)
        except TimeoutError:
            pass
    except Exception:
        pass


# ------------------------------------------------------------------------------ run


def state_dir() -> Path:
    override = os.environ.get("NUCLEOS_HEAVY_DIR")
    if override:
        return Path(override)
    return Path.home() / ".nucleos" / "heavy"


_COMPILING = re.compile(rb"^(?:\x1b\[[0-9;]*m)*\s*(?:\x1b\[[0-9;]*m)*Compiling ")
_ANSI = re.compile(rb"\x1b\[[0-9;?]*[A-Za-z]")
# Cargo's own bar, which it draws even into a pipe once CARGO_TERM_PROGRESS_WHEN=always:
# `    Building [=====>    ] 120/310: crate_a, crate_b(test)` ended by `\r`.
_BAR = re.compile(rb"^\s*Building \[[^\]]*\]\s*(\d+)/(\d+)(?::\s*(.*?))?\s*$")
_RUNNING_BIN = re.compile(
    rb"^\s*Running .*\((?:.*[\\/])?([^\\/)]+?)(?:-[0-9a-f]{16})?(?:\.exe)?\)\s*$")
_DOC_TESTS = re.compile(rb"^\s*Doc-tests (\S+)")
_RUNNING_N = re.compile(rb"^running (\d+) tests?\s*$")
_TEST_DONE = re.compile(rb"^test (.+?) \.\.\. (ok|FAILED|ignored)")
_FINISHED = re.compile(rb"^\s*Finished ")
# cargo-nextest: `Starting 3 tests across 2 binaries (1 test skipped)`, then one line per finished
# test carrying its own counter, `PASS [   0.332s] (1/3) nx::x it`. SLOW and START report a test
# still running, a `TRY n` attempt may yet be retried, and after `Summary` nextest repeats the
# failures: none of those counts as a failure.
_NX_START = re.compile(rb"^\s*Starting (\d+) tests? across (\d+) binar")
_NX_DONE = re.compile(
    rb"^\s*(TRY \d+ )?([A-Z][A-Z-]+)(?:\s+\d+/\d+)?\s+\[[^\]]*\]\s+\(\s*(\d+)/(\d+)\)\s+(.+?)\s*$")
_NX_SUMMARY = re.compile(rb"^\s*Summary \[")
# What cargo says before it builds anything, shown as the prepare phase's current step.
_STEP = re.compile(rb"^\s*(Blocking waiting for file lock on .*|Updating .*|Locking \d+ packages?.*"
                   rb"|Downloading crates.*|Downloaded \d+ crates?.*)$")


def _new_stats() -> dict:
    return {"compiled": False, "test_failed": False, "compile_error": False, "progress": {}}


def _note_progress(seg: bytes, prog: dict) -> bool:
    """Read one output segment into `prog`; True when it is cargo's progress bar (or the
    blank line cargo writes to erase it), which only a terminal should be shown."""
    text = _ANSI.sub(b"", seg).rstrip(b"\r\n")
    m = _BAR.match(text)
    if m:
        prog.update(units_done=int(m.group(1)), units_total=int(m.group(2)),
                    building=(m.group(3) or b"").decode("utf-8", "replace"))
        prog.pop("step", None)
        return True
    if seg.endswith(b"\r") and not text.strip():
        return True
    m = _RUNNING_BIN.match(text) or _DOC_TESTS.match(text)
    if m:
        prog.update(binary=m.group(1).decode("utf-8", "replace"),
                    binaries=prog.get("binaries", 0) + 1, tests_total=None, tests_done=0)
        prog.pop("building", None)
        return False
    m = _RUNNING_N.match(text)
    if m:
        # Only the first count after a binary's `Running` header is that binary's. Tests that
        # re-run their own executable in a child (scheduler.rs, for one) share this output, and
        # the child's `running 1 test` would otherwise reset the total mid-run.
        if prog.get("tests_total") is None:
            prog.update(tests_total=int(m.group(1)), tests_done=0)
        return False
    m = _TEST_DONE.match(text)
    if m:
        prog["tests_done"] = prog.get("tests_done", 0) + 1
        prog["last_test"] = m.group(1).decode("utf-8", "replace")
        if m.group(2) == b"FAILED":
            prog["failed"] = prog.get("failed", 0) + 1
        return False
    m = _STEP.match(text)
    if m and not prog.get("units_total"):
        prog["step"] = m.group(1).decode("utf-8", "replace").strip()
        return False
    if _FINISHED.match(text) and prog.get("units_total"):
        # cargo erases its bar without ever drawing the last unit.
        prog["units_done"] = prog["units_total"]
        return False
    m = _NX_START.match(text)
    if m:
        prog.update(runner="nextest", tests_total=int(m.group(1)), tests_done=0,
                    binaries=int(m.group(2)))
        prog.pop("building", None)
        return False
    if _NX_SUMMARY.match(text):
        prog["summary"] = True
        return False
    m = _NX_DONE.match(text)
    if m and prog.get("runner") == "nextest" and not prog.get("summary"):
        status = m.group(2).decode()
        if status in ("SLOW", "START"):
            return False
        prog.update(tests_done=int(m.group(3)), tests_total=int(m.group(4)),
                    last_test=m.group(5).decode("utf-8", "replace"))
        if not m.group(1) and status not in ("PASS", "SKIP", "FLAKY"):
            prog["failed"] = prog.get("failed", 0) + 1
    return False


_NX_SUM_FLAKY = re.compile(rb"\((\d+) flaky\)")
_MAX_FACT_NAMES = 2000  # bound on the failing / flaky test ids one run keeps


class _TestFacts:
    """What one brokered test command's output says, kept for the log row: counts, the moment the
    tests start (the build is over) and the first failure. Fed segment by segment from the output
    pumps (several threads, hence the lock). Memory is bounded by `_MAX_FACT_NAMES`; failure lines
    are read by heavy_failfirst.line_event, the same reader failed-first uses."""

    def __init__(self, runner: str, line_event) -> None:
        self.runner, self._event = runner, line_event
        self.t0 = time.time()
        self.lock = threading.Lock()
        self.total: int | None = None
        self.done: int | None = None
        self.test_start: float | None = None
        self.fail_t: dict[str, float] = {}  # test id -> seconds of its first failing line
        self.recovered: set[str] = set()  # nextest tests that passed a retry
        self.summary = False
        self.summary_flaky: int | None = None
        self._bin_open = False

    def feed(self, seg: bytes) -> None:
        try:
            text = _ANSI.sub(b"", seg).rstrip(b"\r\n")
            with self.lock:
                self._feed(text)
        except Exception:
            pass  # a parse error never costs the run

    def _start(self) -> None:
        if self.test_start is None:
            self.test_start = time.time() - self.t0

    def _feed(self, text: bytes) -> None:
        if self.runner == "nextest":
            if self.summary:
                m = _NX_SUM_FLAKY.search(text)
                if m and self.summary_flaky is None:
                    self.summary_flaky = int(m.group(1))
                return  # nextest repeats the failures after Summary
            if _NX_SUMMARY.match(text):
                self.summary = True
                m = _NX_SUM_FLAKY.search(text)
                if m:
                    self.summary_flaky = int(m.group(1))
                return
            m = _NX_START.match(text)
            if m:
                self.total, self.done = int(m.group(1)), 0
                self._start()
                return
            m = _NX_DONE.match(text)
            if m and m.group(2) not in (b"SLOW", b"START") and m.group(1) is None:
                # a `TRY n` line is an attempt, not a finished test
                self.done, self.total = int(m.group(3)), int(m.group(4))
        elif self.runner == "cargo-test":
            if _RUNNING_BIN.match(text) or _DOC_TESTS.match(text):
                self._bin_open = True
                self._start()
                return
            m = _RUNNING_N.match(text)
            if m:
                if self._bin_open:  # only the first count after a header is the binary's
                    self.total = (self.total or 0) + int(m.group(1))
                    self._bin_open = False
                return
            if _TEST_DONE.match(text):
                self.done = (self.done or 0) + 1
        if not any(k in text for k in (b"FAIL", b"TIMEOUT", b"SIG", b"LEAK", b"ABORT", b"FLAKY",
                                       b"PASS")):
            return
        ev = self._event(self.runner, text.decode("utf-8", "replace"))
        if ev is None:
            return
        kind, name = ev
        if kind == "fail":
            self.recovered.discard(name)
            if name not in self.fail_t and len(self.fail_t) < _MAX_FACT_NAMES:
                self.fail_t[name] = time.time() - self.t0
        elif kind == "flaky" and len(self.recovered) < _MAX_FACT_NAMES:
            self.recovered.add(name)

    def fields(self, run_s: float) -> dict:
        """The log-row fields; None where the output did not say."""
        with self.lock:
            failed = {n: t for n, t in self.fail_t.items() if n not in self.recovered}
            n_flaky = None  # only nextest retries
            if self.runner == "nextest":
                n_flaky = max(len(self.recovered & set(self.fail_t)), self.summary_flaky or 0)
            ts = self.test_start
            return {
                "tests_total": self.total, "tests_done": self.done,
                "tests_failed": len(failed), "tests_flaky": n_flaky,
                "first_fail_s": round(min(failed.values()), 3) if failed else None,
                "build_s": round(ts, 3) if ts is not None else None,
                "test_s": round(max(run_s - ts, 0.0), 3) if ts is not None else None,
            }

    def flaky_names(self) -> list[str]:
        with self.lock:
            return sorted(self.recovered & set(self.fail_t))


def _segments(buf: bytes, eof: bool) -> tuple[list[bytes], bytes]:
    """Split on `\n`, `\r\n` and a lone `\r`, terminators kept; return (segments, rest).
    A trailing `\r` waits for the next chunk unless at EOF: it may be half of `\r\n`."""
    out, start, i, n = [], 0, 0, len(buf)
    while i < n:
        c = buf[i]
        if c == 0x0A:
            out.append(buf[start:i + 1])
            start = i + 1
        elif c == 0x0D:
            if i + 1 < n:
                if buf[i + 1] != 0x0A:
                    out.append(buf[start:i + 1])
                    start = i + 1
            elif eof:
                out.append(buf[start:i + 1])
                start = i + 1
            else:
                break
        i += 1
    rest = buf[start:]
    if eof and rest:
        out.append(rest)
        rest = b""
    return out, rest


def _pump(src, dst, stats: dict, show_bar: bool = True) -> None:
    """Forward src to dst byte for byte, noting what the stream says on the way. Read in
    chunks, not lines: cargo's bar is redrawn with `\r` and no `\n` for minutes at a time.
    With `show_bar` false the bar's segments are noted and not forwarded."""
    prog = stats.setdefault("progress", {})
    tap = stats.get("tap")
    read = getattr(src, "read1", None) or src.read
    buf = b""
    try:
        while True:
            chunk = read(65536)
            segs, buf = _segments(buf + chunk, eof=not chunk)
            for seg in segs:
                if tap is not None:
                    tap(seg)
                if _COMPILING.match(seg):
                    stats["compiled"] = True
                if b"test result: FAILED" in seg:
                    stats["test_failed"] = True
                if b"could not compile" in seg:
                    stats["compile_error"] = True
                facts = stats.get("facts")
                if facts is not None:
                    facts.feed(seg)
                if _note_progress(seg, prog) and not show_bar:
                    continue
                try:
                    dst.write(seg)
                    dst.flush()
                except Exception:
                    pass
            if not chunk:
                break
    finally:
        try:
            src.close()
        except Exception:
            pass


def _write_progress(path: Path, stats: dict, stop: threading.Event, cpu=None) -> None:
    """Publish stats["progress"] to `path` (read by scripts/heavy_watch.py) while the child
    runs, at most once a second and only when it changed; remove it at the end. With `cpu`
    (seconds used so far by the child's tree) it goes along as `cpu_s`, and the value at the
    first sign of building or testing is kept as stats["prep_cpu_s"]: what preparing cost."""
    last = None
    _, me_ctime = proc_identity(os.getpid())
    try:
        while True:
            snap = dict(stats.get("progress") or {})
            used = cpu() if cpu is not None else None
            if used is not None:
                snap["cpu_s"] = round(used, 1)
                stats.setdefault("cpu_trace", []).append((time.monotonic(), used))
                if "prep_cpu_s" not in stats and any(
                        snap.get(k) for k in ("units_total", "binary", "runner")):
                    stats["prep_cpu_s"] = round(used, 1)
            if snap and snap != last:
                try:
                    path.parent.mkdir(parents=True, exist_ok=True)
                    tmp = path.with_suffix(".tmp")
                    tmp.write_text(json.dumps(dict(snap, pid=os.getpid(), ctime=me_ctime)),
                                   encoding="utf-8")
                    os.replace(tmp, path)
                    last = snap
                except OSError:
                    pass
            if stop.wait(1.0):
                break
    finally:
        try:
            path.unlink()
        except OSError:
            pass


def _progress_step(directory: Path, step: str) -> None:
    """Name what the broker itself is doing before the child starts (the child's progress
    file replaces this one); best effort."""
    try:
        path = directory / "progress" / str(os.getpid())
        path.parent.mkdir(parents=True, exist_ok=True)
        tmp = path.with_suffix(".tmp")
        _, me_ctime = proc_identity(os.getpid())
        tmp.write_text(json.dumps({"step": step, "pid": os.getpid(), "ctime": me_ctime}),
                       encoding="utf-8")
        os.replace(tmp, path)
    except OSError:
        pass


def _isatty(stream) -> bool:
    try:
        return bool(stream.isatty())
    except Exception:
        return False


def terminate_tree(job, proc, group: bool = False) -> None:
    """Kill a child and everything it started. Never raises. `group` (POSIX): the child leads
    its own session/process group, so the whole group is killed, not just the child."""
    try:
        if os.name == "nt":
            if job is not None:
                import ctypes
                from ctypes import wintypes

                k32 = ctypes.WinDLL("kernel32", use_last_error=True)
                k32.TerminateJobObject.argtypes = [wintypes.HANDLE, wintypes.UINT]
                k32.TerminateJobObject.restype = wintypes.BOOL
                if k32.TerminateJobObject(job, 75):
                    return
            subprocess.run(["taskkill", "/F", "/T", "/PID", str(proc.pid)],
                           capture_output=True, timeout=20)
        else:
            if group:
                try:
                    os.killpg(proc.pid, signal.SIGKILL)
                    return
                except Exception:
                    pass
            proc.kill()
    except Exception:
        pass


def _watch_yield(proc, job, in_job: bool, stats: dict, yield_check, stop,
                 group: bool = False) -> None:
    """Every 2 polls, ask `yield_check`; once it says yes, stop the child and say why."""
    interval = 2 * _env_float("NUCLEOS_HEAVY_POLL_S", 0.5)
    while not stop.wait(interval):
        if proc.poll() is not None:
            return
        try:
            yes = bool(yield_check())
        except Exception:
            yes = False
        if yes and proc.poll() is None:
            stats["preempted"] = True
            terminate_tree(job if in_job else None, proc, group=group)
            return


def _cargo_still_building(prog: dict) -> bool:
    """True until cargo leaves its build phase: it queues for a file lock (another command is doing
    the work, and that one has its own watcher) or its bar has units left. Under sccache rustc runs
    in the sccache server, outside the child's tree, so a long legitimate compile shows no CPU here.
    The price is accepted: a compile that is really stuck is not caught.

    A sign that the command moved on outranks both: `step` survives a lock that was granted with
    nothing to build, so a test binary hung after it would be spared. So does a finished bar:
    `cargo run` prints a `Running` header that sets no `binary`, and nextest lists its binaries
    before `Starting`, and a hang in either must count."""
    if any(prog.get(k) for k in ("binary", "runner")):
        return False
    if str(prog.get("step") or "").startswith("Blocking waiting for file lock"):
        return True
    total = prog.get("units_total")
    return bool(total) and prog.get("units_done", 0) < total


def _gdb_path() -> str | None:
    """The gdb to dump threads with: NUCLEOS_HEAVY_GDB ("0" = no dump), the fixed path, PATH."""
    raw = os.environ.get("NUCLEOS_HEAVY_GDB")
    if raw == "0":
        return None
    if raw:
        return raw
    if os.name == "nt" and os.path.isfile(GDB_FIXED_PATH):
        return GDB_FIXED_PATH
    return shutil.which("gdb")


def _stall_dump_file(pid: int) -> Path | None:
    """An empty file for the dump, in the dev home's scratch dir or else the temp dir."""
    name = f"heavy-stall-{time.strftime('%Y%m%d-%H%M%S')}-{pid}.txt"
    for base in (_dev_home() / "scratch", Path(tempfile.gettempdir())):
        try:
            base.mkdir(parents=True, exist_ok=True)
            path = base / name
            path.touch()
            return path
        except OSError:
            continue
    return None


def _dump_threads(gdb: str, root: int, path: Path) -> bool:
    """Append what the deepest processes under `root` are blocked on to `path`, all within
    NUCLEOS_HEAVY_GDB_TIMEOUT_SECS; True if some gdb finished cleanly. gdb's output goes only to
    the file: on the broker's own pipes, a grandchild of gdb that outlives it would hold them
    open, and the broker's caller would wait for that grandchild."""
    budget = _env_float("NUCLEOS_HEAVY_GDB_TIMEOUT_SECS", GDB_DEFAULT_TIMEOUT_S)
    deadline = time.monotonic() + budget
    try:
        edges = (_win_process_edges() if os.name == "nt"
                 else [(pid, row[0]) for pid, row in _posix_process_rows().items()])
        tree = _tree_pids(root, edges)
    except Exception:
        tree = [root]
    posix = os.name != "nt"
    kw = {"start_new_session": True} if posix else {"creationflags": 0x08000000}  # CREATE_NO_WINDOW
    done = False
    with open(path, "ab") as sink:
        for pid in reversed(tree[-GDB_MAX_PROCESSES:]):
            left = deadline - time.monotonic()
            if left <= 0:
                break
            sink.write(f"=== pid {pid} (child {root})\n".encode())
            sink.flush()
            dump = subprocess.Popen(
                [gdb, "--batch", "-nx", "-p", str(pid), "-ex", "set pagination off",
                 "-ex", "info threads", "-ex", "thread apply all bt 22"],
                stdin=subprocess.DEVNULL, stdout=sink, stderr=subprocess.STDOUT, **kw)
            try:
                if dump.wait(timeout=left) == 0:
                    done = True
            except subprocess.TimeoutExpired:
                terminate_tree(None, dump, group=posix)
                try:
                    dump.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    pass
                sink.write(f"=== gdb expired after {budget:g}s\n".encode())
                break
    return done


def _report_stall(proc, idle_s: float, limit: float) -> None:
    """Say on stderr that the child is stuck, then try the dump. Never raises, and takes at most
    the dump's time limit: neither may stand between a stuck command and its death."""
    def say(text: str) -> None:
        try:
            sys.stderr.write(f"heavy: {text}\n")
            sys.stderr.flush()
        except Exception:
            pass

    try:
        gdb = _gdb_path()
        path = _stall_dump_file(proc.pid) if gdb else None
        dump = f"thread dump: {path}" if path else "no thread dump"
        say(f"STUCK: no CPU for {idle_s:.0f}s in the process tree of pid {proc.pid} (limit "
            f"{limit:g}s). The command is stuck, it did not fail a test; {dump}. Killing it, "
            f"exit {EXIT_STALLED}: do not re-run it blindly")
        if gdb and path and not _dump_threads(gdb, proc.pid, path):
            say(f"the thread dump did not complete, see {path}")
    except Exception as exc:
        say(f"the thread dump failed: {exc!r}")


def _watch_stall(proc, job, in_job: bool, stats: dict, limit: float, stop,
                 group: bool = False) -> None:
    """Kill the child (stats["stalled"]) once its tree's CPU has not changed for `limit` seconds.
    "Changed", not "grew": the sum over a tree with no job falls when a process exits. A reading
    that fails, cargo still in its build phase and a machine that slept all restart the clock."""
    interval = max(0.2, min(5.0, limit / 4))
    last_cpu = None
    since = tick = time.monotonic()
    while not stop.wait(interval):
        if proc.poll() is not None or stats.get("preempted"):
            return
        try:
            cpu = job_cpu_seconds(job) if in_job else _tree_cpu_seconds(proc.pid)
        except Exception:
            cpu = None
        now = time.monotonic()
        slept = now - tick > interval + 60
        tick = now
        if stats.get("suspended"):
            # Frozen by the pressure guard: no CPU is expected, and the clock restarts at thaw.
            last_cpu, since = cpu, now
            continue
        if (cpu is None or cpu != last_cpu or slept
                or _cargo_still_building(stats.get("progress") or {})):
            last_cpu, since = cpu, now
            continue
        if now - since < limit:
            continue
        # Set before the dump: a gdb that dies attached can take the child with it, and that exit
        # must still read as a stall.
        stats["stalled"] = True
        _report_stall(proc, now - since, limit)
        if proc.poll() is None:
            terminate_tree(job if in_job else None, proc, group=group)
        return


def _update_own_held(directory: Path, me_ctime, fields: dict, wait: float = 1.0) -> bool:
    """Merge `fields` into this process's own `held/<pid>` record, atomically and under the Mutex
    (drop_token_weight rewrites the same file). Never creates a record: it needs the one this
    very process wrote (same pid and creation time). The replacement keeps the original's
    mtime/atime, because the settle window and status read the admission time from it. Never
    raises; False when nothing was written. `wait` 0 tries the Mutex once and skips quietly
    (no timeout trace row) when it is busy."""
    # Its own tmp name (not drop_token_weight's `.held-<pid>.tmp`), and only a tmp this call
    # wrote is ever unlinked: a Mutex timeout must not delete the other writer's file.
    tmp = Path(directory) / f".held-{os.getpid()}.upd.tmp"
    created = False
    try:
        with Mutex(directory, wait, quiet=wait <= 0):
            path = Path(directory) / "held" / str(os.getpid())
            rec = json.loads(path.read_text(encoding="utf-8"))
            if rec.get("pid") != os.getpid() or rec.get("ctime") != me_ctime:
                return False
            rec.update(fields)
            created = True
            tmp.write_text(json.dumps(rec), encoding="utf-8")
            st = path.stat()
            os.utime(tmp, ns=(st.st_atime_ns, st.st_mtime_ns))
            os.replace(tmp, path)
            return True
    except BaseException as exc:
        if created:
            try:
                tmp.unlink()
            except OSError:
                pass
        if not isinstance(exc, Exception):
            raise
        return False


HELD_PEAK_S = 2.0

# ---------------------------------------------------------------- runtime pressure guard
# Windows only. Each wrapper watches the machine's free RAM from the 2 s held-record thread.
# Below the admission floor the NEWEST running held job is frozen (NtSuspendProcess on every
# process of its job object); the OLDEST frozen one thaws once free RAM has stayed above
# floor + 4 GB for 2 ticks; below floor/2 for 10 s on end the newest held job is killed
# (exit 75, "retry"). The decision is a pure function of the held records, so every wrapper
# reaches the same verdict and only the wrapper it names acts. NUCLEOS_HEAVY_GUARD=0 turns the
# guard and the below-normal start priority off.

PRESSURE_RESUME_MARGIN_MB = 4096.0
PRESSURE_RESUME_TICKS = 2
PRESSURE_CRITICAL_S = 10.0
BELOW_NORMAL_PRIORITY_CLASS = 0x00004000


def pressure_guard_enabled() -> bool:
    """The guard (and the below-normal priority of brokered children) runs on Windows unless
    NUCLEOS_HEAVY_GUARD is 0."""
    return os.name == "nt" and os.environ.get("NUCLEOS_HEAVY_GUARD", "1").strip() != "0"


def _held_order(rec: dict) -> tuple[float, int]:
    at = rec.get("admitted_at")
    try:
        pid = int(rec.get("pid"))
    except (TypeError, ValueError):
        pid = 0
    return (float(at) if isinstance(at, (int, float)) and not isinstance(at, bool) else 0.0, pid)


def _max_frozen_s() -> float:
    """How long a job may stay frozen (NUCLEOS_HEAVY_MAX_FROZEN_S, default 180)."""
    try:
        return float(os.environ.get("NUCLEOS_HEAVY_MAX_FROZEN_S", "180"))
    except ValueError:
        return 180.0


def pressure_decide(me: int, held: list, avail_mb: float, floor_mb: float, state: dict,
                    now: float, tick_s: float = 2.0) -> str:
    """What the wrapper of pid `me` must do on this tick: "suspend", "resume", "kill" or "".
    `held` are the held records (admission time in `admitted_at`, `suspended` epoch while
    frozen); `state` is this wrapper's own memory (resume ticks, critical timer), updated here,
    so call it once per tick whatever the answer.

    - kill: free RAM below floor/2 for PRESSURE_CRITICAL_S continuously (the timer restarts when
      the newest held job changes, so one kill never cascades into the next at once); the newest
      held job, frozen or not, is the one.
    - suspend: free RAM below the floor; the newest NON-suspended job, only while another job
      still runs (the oldest is never frozen, or an outside memory hog could freeze everything
      for good), and no freeze is already less than one tick old machine-wide.
    - resume: free RAM above floor + PRESSURE_RESUME_MARGIN_MB for PRESSURE_RESUME_TICKS ticks;
      the oldest frozen job (by admission). Since only that wrapper acts, one thaw per tick.
    - resume regardless of RAM: the oldest frozen job when no running job is left to free
      memory, or once it has been frozen NUCLEOS_HEAVY_MAX_FROZEN_S; past that time it is
      killed instead when free RAM is still under the floor.
    Only guarded records (`"guarded": true`, written by a wrapper that runs a PressureGuard)
    take part: an unguarded wrapper could never act on a verdict naming it."""
    recs = sorted((r for r in held if isinstance(r, dict) and r.get("pid") is not None
                   and r.get("guarded")), key=_held_order)
    if not recs:
        return ""
    newest = int(recs[-1]["pid"])
    if avail_mb < floor_mb / 2:
        if state.get("crit_for") != newest or state.get("crit_since") is None:
            state["crit_for"], state["crit_since"] = newest, now
    else:
        state["crit_for"], state["crit_since"] = None, None
    crit = state.get("crit_since") is not None and now - state["crit_since"] >= PRESSURE_CRITICAL_S
    if avail_mb > floor_mb + PRESSURE_RESUME_MARGIN_MB:
        state["ok_ticks"] = state.get("ok_ticks", 0) + 1
    else:
        state["ok_ticks"] = 0
    if crit:
        return "kill" if newest == me else ""
    active = [r for r in recs if not r.get("suspended")]
    frozen = [r for r in recs if r.get("suspended")]
    if frozen and int(frozen[0]["pid"]) == me:
        if not active:
            return "resume"  # nothing runs: waiting for RAM would freeze it for good
        at = frozen[0]["suspended"]
        if (isinstance(at, (int, float)) and not isinstance(at, bool)
                and now - float(at) >= _max_frozen_s()):
            return "resume" if avail_mb >= floor_mb else "kill"
    if avail_mb < floor_mb:
        stamps = [float(r["suspended"]) for r in recs
                  if isinstance(r.get("suspended"), (int, float))
                  and not isinstance(r.get("suspended"), bool)]
        fresh = bool(stamps) and now - max(stamps) < tick_s
        if len(active) >= 2 and int(active[-1]["pid"]) == me and not fresh:
            return "suspend"
        return ""
    if state["ok_ticks"] >= PRESSURE_RESUME_TICKS:
        if frozen and int(frozen[0]["pid"]) == me:
            return "resume"
    return ""


class _WinProcOps:
    """The Windows calls of the guard: the pids of a job object and NtSuspendProcess /
    NtResumeProcess on one pid. Each returns a falsy value on failure and never raises."""

    PROCESS_SUSPEND_RESUME = 0x0800
    MAX_PIDS = 4096

    def __init__(self) -> None:
        import ctypes
        from ctypes import wintypes

        self._ct = ctypes
        self._wt = wintypes
        self._k32 = ctypes.WinDLL("kernel32", use_last_error=True)
        self._nt = ctypes.WinDLL("ntdll")
        self._k32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
        self._k32.OpenProcess.restype = wintypes.HANDLE
        self._k32.CloseHandle.argtypes = [wintypes.HANDLE]
        self._k32.QueryInformationJobObject.argtypes = [
            wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD, ctypes.c_void_p]
        self._k32.QueryInformationJobObject.restype = wintypes.BOOL
        for name in ("NtSuspendProcess", "NtResumeProcess"):
            fn = getattr(self._nt, name)
            fn.argtypes = [wintypes.HANDLE]
            fn.restype = ctypes.c_long

    def job_pids(self, job) -> list[int]:
        ct, wt = self._ct, self._wt

        class PIDLIST(ct.Structure):  # JOBOBJECT_BASIC_PROCESS_ID_LIST
            _fields_ = [("NumberOfAssignedProcesses", wt.DWORD),
                        ("NumberOfProcessIdsInList", wt.DWORD),
                        ("ProcessIdList", ct.c_size_t * self.MAX_PIDS)]

        try:
            info = PIDLIST()
            # JobObjectBasicProcessIdList = 3. ERROR_MORE_DATA still fills the list.
            self._k32.QueryInformationJobObject(job, 3, ct.byref(info), ct.sizeof(info), None)
            n = min(int(info.NumberOfProcessIdsInList), self.MAX_PIDS)
            return [int(info.ProcessIdList[i]) for i in range(n)]
        except Exception:
            return []

    def _apply(self, fn_name: str, pid: int) -> bool:
        try:
            h = self._k32.OpenProcess(self.PROCESS_SUSPEND_RESUME, False, int(pid))
            if not h:
                return False
            try:
                return getattr(self._nt, fn_name)(h) >= 0
            finally:
                self._k32.CloseHandle(h)
        except Exception:
            return False

    def suspend(self, pid: int) -> bool:
        return self._apply("NtSuspendProcess", pid)

    def resume(self, pid: int) -> bool:
        return self._apply("NtResumeProcess", pid)


class PressureGuard:
    """The per-wrapper side of the guard: one `tick()` per held-record refresh. Everything that
    touches the machine is injected (`ops`: job_pids/suspend/resume, `read_mem`: probe dict,
    `read_held`: held records, `update_held`: merge fields into the own record, `terminate`,
    `clock`), so the decisions are testable without processes. Never raises out of tick()."""

    def __init__(self, directory: Path, job, proc, stats: dict, me_ctime=None, *, ops=None,
                 read_mem=None, read_held=None, update_held=None, terminate=None,
                 clock=time.time, floor=None, me: int | None = None) -> None:
        self.directory = Path(directory)
        self.job, self.proc, self.stats = job, proc, stats
        self.me = os.getpid() if me is None else me
        self.ops = ops if ops is not None else _WinProcOps()
        self.read_mem = read_mem or (lambda: _cost_mod().probe())
        self.read_held = read_held or (lambda: [
            r for _, r in _entries(self.directory / "held", reap=False, alive=_alive_c)])
        self.update_held = update_held or (
            lambda fields: _update_own_held(self.directory, me_ctime, fields))
        self.terminate = terminate or (lambda: terminate_tree(job, proc))
        self.clock = clock
        self.floor = floor or (lambda p: _cost_mod().guard_floor_mb(p))
        self.state: dict = {}
        self.frozen: set[int] = set()
        self.suspended = False
        self.recorded = True  # whether the own held record shows the current suspended state
        self.since = 0.0
        self.killed = False

    def _record(self, value) -> None:
        self.recorded = bool(self.update_held({"suspended": value}))

    def _freeze_new(self) -> int:
        n = 0
        for pid in self.ops.job_pids(self.job):
            if pid not in self.frozen and self.ops.suspend(pid):
                self.frozen.add(pid)
                n += 1
        return n

    def tick(self) -> str:
        try:
            return self._tick()
        except Exception:
            return ""

    def _tick(self) -> str:
        if self.killed:
            return ""  # one kill, one PRESSURE line: the tree is already being terminated
        p = self.read_mem()
        avail = float(p["avail_mb"])
        floor = float(self.floor(p))
        now = self.clock()
        act = pressure_decide(self.me, self.read_held(), avail, floor, self.state, now)
        if act == "kill":
            self.killed = True
            self.stats["pressure"] = True
            self.stats["suspended"] = False
            try:
                sys.stderr.write(
                    f"heavy: PRESSURE: free RAM {avail:.0f} MB, floor {floor:.0f} MB (critical for "
                    f"{PRESSURE_CRITICAL_S:g}s, or frozen too long); killing this job, exit "
                    f"{EXIT_QUEUE_TIMEOUT}: run it again later\n")
                sys.stderr.flush()
            except Exception:
                pass
            self.terminate()
            return act
        if act == "suspend" and not self.suspended:
            if self._freeze_new():
                self.suspended, self.since = True, now
                self.stats["suspended"] = True
                self._record(now)
                return act
            return ""
        if act == "resume" and self.suspended:
            for pid in sorted(self.frozen):
                self.ops.resume(pid)
            self.frozen.clear()
            self.suspended = False
            self.stats["suspended"] = False
            self.stats["suspended_s"] = round(
                self.stats.get("suspended_s", 0.0) + now - self.since, 1)
            self._record(None)
            return act
        if self.suspended:
            self._freeze_new()  # a process that appeared after the freeze joins it
            self.stats["suspended"] = True
        if not self.recorded:
            self._record(self.since if self.suspended else None)
        return ""


def _watch_held_peak(directory: Path, job, stop: threading.Event, extra: dict | None = None,
                     interval: float = HELD_PEAK_S, guard=None) -> None:
    """While the child runs, refresh `peak_mb_so_far` (the job object's peak memory) in this
    process's held record about every `interval` seconds, so admission can reserve only what
    the job has yet to take. `extra` (e.g. cargo_jobs) goes in with the first write. Writes only
    when something changed; never raises. With a `guard` (PressureGuard) it also takes one
    pressure tick per round."""
    _, me_ctime = proc_identity(os.getpid())
    pending = dict(extra or {})
    last = None
    try:
        hc = _cost_mod()
    except Exception:
        hc = None
    while True:
        try:
            fields = dict(pending)
            peak = hc.job_peak_mem_mb(job) if (hc is not None and job is not None) else None
            if peak is not None and peak != last:
                fields["peak_mb_so_far"] = peak
            # try-once: a busy Mutex skips this tick, `pending` stays and the next tick retries
            if fields and _update_own_held(directory, me_ctime, fields, wait=0):
                pending = {}
                if "peak_mb_so_far" in fields:
                    last = fields["peak_mb_so_far"]
        except Exception:
            pass
        if guard is not None:
            guard.tick()  # never raises
        _anomaly_trigger(directory, {})  # a pass can run while a long job runs; one stat when fresh
        _lane_beat(directory)
        if stop.wait(interval):
            return


def _watch_phase(stats: dict, cb, stop: threading.Event) -> None:
    """Call `cb` once, as soon as the output has shown a `Running ...`/`Doc-tests` header or
    nextest's `Starting N tests across M binaries` line (printed once the build is over): the
    compile is over, the tests have started. Polls the stats the pump threads fill; never
    raises."""
    while not stop.wait(0.25):
        try:
            prog = stats.get("progress", {})
            if prog.get("binary") or prog.get("runner") == "nextest":
                try:
                    cb()
                except Exception:
                    pass
                return
        except Exception:
            return


def _add_cache_env(env: dict) -> None:
    """Add the daemon-written cache relocation env (see "Pool cap") for keys `env` does not set,
    unless the project around the cwd opted out. Fail-open: on any error env is untouched."""
    try:
        if project_opt_out(Path.cwd()):
            return
        env.update(cache_env(load_config(_dev_home()), env))
    except Exception:
        pass


def run_child(argv: list[str], env: dict | None, job, low: bool = False,
              progress: Path | None = None, yield_check=None,
              on_test_phase=None, tap=None, facts=None, held_dir: Path | None = None,
              held_extra: dict | None = None) -> tuple[int, dict]:
    """Run argv, streaming stdout/stderr through; return (exit, stats). `low` runs it at
    below-normal CPU priority (Windows) with no console window of its own. With `progress`,
    that file holds, while it runs, the CPU its tree has used and what the output says about
    units and tests; a cargo child is asked to draw its bar into the pipe for that. With
    `yield_check`, the child is stopped (stats["preempted"]) as soon as it returns True. On every
    path, a child whose tree stops using CPU is killed and the exit is EXIT_STALLED (see
    _watch_stall): the exit comes from here because the killed tree's own says nothing."""
    stats = _new_stats()
    if env is not None:
        _add_cache_env(env)
    if tap is not None:
        stats["tap"] = tap  # called with every output segment (heavy_failfirst)
    if facts is not None:
        stats["facts"] = facts  # fed with every output segment (the log row's test facts)
    # CreateProcess finds only `.exe` without an extension, so `npm`/`npx` (`.cmd` shims)
    # failed with WinError 2: resolve argv[0] through PATH and PATHEXT the way a shell would.
    if argv and not os.path.dirname(argv[0]):
        found = shutil.which(argv[0], path=(env or os.environ).get("PATH"))
        if found:
            argv = [found] + list(argv[1:])
    out = getattr(sys.stdout, "buffer", sys.stdout)
    err = getattr(sys.stderr, "buffer", sys.stderr)
    show_bar = True
    if progress is not None and env is not None and _is_cargo(argv):
        # The bar is turned on for the watch; the caller sees it only if it asked for it or
        # is a terminal, so an agent's captured output stays what it was.
        show_bar = "CARGO_TERM_PROGRESS_WHEN" in env or _isatty(err)
        env.setdefault("CARGO_TERM_PROGRESS_WHEN", "always")
        env.setdefault("CARGO_TERM_PROGRESS_WIDTH", "100")
    if env is not None and _is_cargo(argv):
        sanitize_cargo_env(env)
    before = os.times()
    flags = 0
    if low and os.name == "nt":
        flags = 0x00004000 | 0x08000000  # BELOW_NORMAL_PRIORITY_CLASS | CREATE_NO_WINDOW
    elif job is not None and pressure_guard_enabled():
        flags = BELOW_NORMAL_PRIORITY_CLASS  # a brokered child never outranks the desktop
    # A child that may be killed (preempted or stuck) gets its own process group on POSIX, so
    # killing it takes its compiler children too and not the broker (which already runs in its
    # own session).
    limit = stall_secs()
    own_group = (yield_check is not None or limit > 0) and os.name != "nt"
    popen_kw = {"start_new_session": True} if own_group else {}
    # stdin is never inherited: a queued command has nobody to read from, and on Windows a dead
    # inherited handle (a daemon started without a console) fails the spawn with WinError 6.
    proc = subprocess.Popen(
        argv, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        creationflags=flags, **popen_kw
    )
    try:
        in_job = assign_to_job(job, proc)
    except Exception:
        in_job = False
    cpu = (lambda: job_cpu_seconds(job)) if in_job else None
    threads = [
        threading.Thread(target=_pump, args=(proc.stdout, out, stats, show_bar), daemon=True),
        threading.Thread(target=_pump, args=(proc.stderr, err, stats, show_bar), daemon=True),
    ]
    stop = threading.Event()
    writer = None
    if yield_check is not None:
        threading.Thread(target=_watch_yield,
                         args=(proc, job, in_job, stats, yield_check, stop, own_group),
                         daemon=True).start()
    stall_watch = None
    if limit > 0:
        stall_watch = threading.Thread(target=_watch_stall,
                                       args=(proc, job, in_job, stats, limit, stop, own_group),
                                       daemon=True)
        stall_watch.start()
    if progress is not None:
        writer = threading.Thread(target=_write_progress, args=(progress, stats, stop, cpu),
                                  daemon=True)
        writer.start()
    peak_watch = None
    if held_dir is not None:
        guard = None
        if in_job and pressure_guard_enabled():
            try:
                guard = PressureGuard(held_dir, job, proc, stats,
                                      proc_identity(os.getpid())[1])
                held_extra = dict(held_extra or {}, guarded=True)
            except Exception:
                guard = None
        peak_watch = threading.Thread(target=_watch_held_peak,
                                      args=(held_dir, job if in_job else None, stop, held_extra),
                                      kwargs={"guard": guard}, daemon=True)
        peak_watch.start()
    phase = None
    if on_test_phase is not None:
        phase = threading.Thread(target=_watch_phase, args=(stats, on_test_phase, stop),
                                 daemon=True)
        phase.start()
    for t in threads:
        t.start()
    try:
        code = proc.wait()
    except BaseException:
        # In its own session the child no longer gets the terminal's Ctrl-C with the broker.
        if own_group:
            terminate_tree(None, proc, group=True)
        raise
    if code == 0 and stats.get("preempted"):
        # It finished on its own between the watcher's poll and the kill: nothing was stopped.
        stats.pop("preempted", None)
    for t in threads:
        t.join(timeout=10)
    stop.set()
    if stall_watch is not None:
        stall_watch.join(timeout=5)
    if peak_watch is not None:
        peak_watch.join(timeout=5)  # a refresh must not land after the token is released
    if stats.get("stalled"):
        if code == 0:
            stats.pop("stalled", None)  # as with `preempted`: it finished before the kill
        else:
            code = EXIT_STALLED
    elif stats.get("pressure"):
        if code == 0:
            stats.pop("pressure", None)  # it finished before the kill
        else:
            code = EXIT_QUEUE_TIMEOUT  # retry: the machine, not the command, ran out of room
    if writer is not None:
        writer.join(timeout=5)
    if phase is not None:
        phase.join(timeout=5)  # a drop must not land after the token is released
    used = cpu() if cpu is not None else None
    if used is None and os.name != "nt":
        after = os.times()
        used = (after.children_user - before.children_user
                + after.children_system - before.children_system)
    if used is not None:
        stats["cpu_s"] = round(used, 1)
    return code, stats


# ------------------------------------------------------------------ cargo fingerprint

FP_SUBCOMMANDS = ("test", "check", "build", "clippy", "doc", "bench", "run")
# Cargo options that consume the next token, so it is never mistaken for a positional filter.
_VALUE_FLAGS = {
    "-p", "--package", "--test", "--bench", "--example", "--bin", "--features", "-F",
    "--manifest-path", "--target", "--target-dir", "--profile", "--exclude", "-j", "--jobs",
    "--color", "--message-format", "--config", "-Z", "--lockfile-path", "--timings",
}


def _real(path) -> str:
    return os.path.normcase(os.path.realpath(str(path)))


def _is_cargo(argv: list[str]) -> bool:
    base = os.path.basename(argv[0]).lower() if argv else ""
    return os.path.splitext(base)[0] == "cargo"


def _strip_stale_b(flags: list[str]) -> tuple[list[str], bool]:
    """Drop `-B <dir>` / `-B<dir>` / `-Clink-arg=-B<dir>` whose absolute dir does not exist
    (a toolchain path of another user profile). Returns (flags, changed)."""
    out, changed, i = [], False, 0
    while i < len(flags):
        f, path, skip = flags[i], None, 0
        nxt = flags[i + 1] if i + 1 < len(flags) else ""
        if f in ("-B", "-Clink-arg=-B") and nxt:
            path, skip = nxt, 1  # `-B <dir>` as two tokens
        elif f.startswith("-Clink-arg=-B"):
            path = f[len("-Clink-arg=-B"):]
        elif f.startswith("-B"):
            path = f[2:]
        elif f == "-C" and nxt.startswith("link-arg=-B"):
            path, skip = nxt[len("link-arg=-B"):], 1
        if path and os.path.isabs(path) and not os.path.isdir(path):
            changed, i = True, i + 1 + skip
            continue
        out.append(f)
        i += 1
    return out, changed


def _argv_sets_jobs(argv: list[str]) -> bool:
    """Whether the cargo argv itself sets its parallelism: -j N, -jN, --jobs N, --jobs=N before
    any `--` (what follows goes to the test binary)."""
    for a in argv[1:]:
        if a == "--":
            return False
        if a in ("-j", "--jobs") or a.startswith("--jobs=") or (
                a.startswith("-j") and a[2:].isdigit()):
            return True
    return False


def apply_cargo_jobs(env: dict | None, argv: list[str], pred_cores,
                     logical: int | None = None, cargo_held: int = 0) -> int | None:
    """Cap a cargo child's parallelism: set CARGO_BUILD_JOBS in `env` to its machine share,
    logical // `cargo_held` (the cargo jobs holding a token, this one included), raised to
    ceil(pred_cores) or 4 when the share is smaller, and at most the logical cores; unless the
    caller's env already has it or argv has -j/--jobs. The share does not come from history on
    purpose: pred_cores is measured on runs this very variable capped, so sizing the cap from it
    alone could only ratchet down. NUCLEOS_HEAVY_CARGO_JOBS: unset = that rule, an integer = a
    fixed value, 0 = off. Returns the value set, or None when nothing was. Never raises."""
    try:
        if (env is None or not _is_cargo(argv) or env.get("CARGO_BUILD_JOBS")
                or _argv_sets_jobs(argv)):
            return None
        raw = os.environ.get("NUCLEOS_HEAVY_CARGO_JOBS")
        lg = max(1, int(logical or os.cpu_count() or 1))
        if raw is not None and raw.strip() != "":
            n = int(raw)
            if n <= 0:
                return None
        else:
            if not isinstance(pred_cores, (int, float)) or isinstance(pred_cores, bool):
                pred_cores = 0
            hc = _cost_mod()
            share = int(hc.cpu_share(lg, cargo_held)) if hc is not None else 0
            n = min(max(4, share, -int(-float(pred_cores) // 1)), lg)
        env["CARGO_BUILD_JOBS"] = str(n)
        return n
    except Exception:
        return None


def apply_test_threads(env: dict | None, cls, logical: int, suites_held: int) -> int | None:
    """Give a full-suite child its share of the CPUs through the environment: NEXTEST_TEST_THREADS
    and RUST_TEST_THREADS = max(2, logical // suites_held), plus NUCLEOS_HEAVY_CPU_SHARE for the
    record. A variable already in `env` is never overridden; NUCLEOS_HEAVY_CPU_SHARE=0 turns the
    whole thing off. Returns the share, or None when nothing was set. Never raises."""
    try:
        if env is None:
            return None
        hc = _cost_mod()
        if hc is None or not hc.is_suite_class(cls):
            return None
        if env.get("NUCLEOS_HEAVY_CPU_SHARE") == "0" or os.environ.get("NUCLEOS_HEAVY_CPU_SHARE") == "0":
            return None
        n = int(hc.cpu_share(logical, suites_held))
        for k in ("NEXTEST_TEST_THREADS", "RUST_TEST_THREADS"):
            if not env.get(k):
                env[k] = str(n)
        env.setdefault("NUCLEOS_HEAVY_CPU_SHARE", str(n))
        return n
    except Exception:
        return None


SCCACHE_DEFAULT_PORT = "4226"  # sccache's own default, pinned so every job meets one server


def pin_sccache_env(env: dict) -> dict:
    """Make every cargo child talk to ONE sccache server with ONE cache. The server is per port
    and takes its dir/size from whichever client starts it first, so jobs that differ in these
    vars (or in the user env they inherit) split the cache. Existing values win (override).

    CARGO_INCREMENTAL=0: the dev profile compiles workspace members incrementally, and sccache
    refuses every incremental compile (`CannotCache(incremental)` in its log, measured
    2026-12-09 for nucleos_base). With it off the members become cacheable across target dirs.
    The value is a constant, so it is byte-identical in every worktree.

    SCCACHE_IDLE_TIMEOUT=0: the server stays up between jobs instead of exiting when idle and
    being restarted by a rustc inside some job's kill-on-close job (see ensure_sccache_server).
    Edits env in place and returns it."""
    env.setdefault("SCCACHE_IDLE_TIMEOUT", "0")
    env.setdefault("SCCACHE_DIR", str(_dev_home() / "sccache"))
    env.setdefault("SCCACHE_CACHE_SIZE", "10G")
    env.setdefault("SCCACHE_SERVER_PORT", SCCACHE_DEFAULT_PORT)
    env.setdefault("CARGO_INCREMENTAL", "0")
    return env


def _sccache_exe(env: dict) -> str | None:
    wrapper = env.get("RUSTC_WRAPPER") or ""
    if wrapper and "sccache" in os.path.basename(wrapper).lower() and os.path.exists(wrapper):
        return wrapper
    return shutil.which("sccache", path=env.get("PATH"))


def _sccache_wrapper(env: dict) -> str | None:
    """The sccache a cargo child will wrap rustc with, or None when it uses none. Cargo's own
    precedence: RUSTC_WRAPPER (even empty), CARGO_BUILD_RUSTC_WRAPPER, then
    `build.rustc-wrapper` in the user-level cargo config."""
    wrapper = env.get("RUSTC_WRAPPER", env.get("CARGO_BUILD_RUSTC_WRAPPER"))
    if wrapper is None:
        import tomllib

        home = Path(env.get("CARGO_HOME") or (_own_profile(env) + "/.cargo"))
        cfg = home / "config.toml"
        if not cfg.is_file():
            cfg = home / "config"
        if not cfg.is_file():
            return None
        data = tomllib.loads(cfg.read_text(encoding="utf-8"))
        wrapper = (data.get("build") or {}).get("rustc-wrapper")
    if not isinstance(wrapper, str) or "sccache" not in os.path.basename(wrapper).lower():
        return None
    return _sccache_exe(dict(env, RUSTC_WRAPPER=wrapper))


def ensure_sccache_server(env: dict, timeout: float = 15.0) -> None:
    """Start the shared sccache server OUTSIDE any job's kill-on-close job, before the child that
    would otherwise start it is spawned.

    WHY (#802, #811): the first rustc client starts the server, so it was born inside that run's
    job object and died with it (normal exit, stall or pressure kill), cutting every other build's
    connection ("error reading compile response from server ... os error 10054").

    A non-zero exit means a server already runs. An isolated broker (NUCLEOS_HEAVY_DIR, the
    tests) never starts one, since it would take over the machine's port with its own cache dir;
    NUCLEOS_HEAVY_SCCACHE_START=1/0 forces it on or off. Best effort: never raises."""
    try:
        switch = env.get("NUCLEOS_HEAVY_SCCACHE_START")
        if switch == "0" or (switch != "1" and env.get("NUCLEOS_HEAVY_DIR")):
            return
        exe = _sccache_wrapper(env)
        if not exe:
            return
        # DEVNULL: a server that inherits a pipe keeps it open and the reader waits for ever.
        # cwd: on Windows a long-lived server would pin the worktree it was started in.
        kw: dict = dict(env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                        stderr=subprocess.DEVNULL, timeout=timeout, cwd=tempfile.gettempdir())
        cmd = [exe, "--start-server"]
        if os.name != "nt":
            subprocess.run(cmd, start_new_session=True, **kw)
            return
        no_window, breakaway = 0x08000000, 0x01000000  # CREATE_BREAKAWAY_FROM_JOB
        try:
            subprocess.run(cmd, creationflags=no_window | breakaway, **kw)
        except OSError:
            # An outer job that forbids breakaway refuses CreateProcess.
            subprocess.run(cmd, creationflags=no_window, **kw)
    except Exception:
        pass


def _ensure_sccache_wmi_fallback(env: dict) -> None:
    """#805: start the shared sccache server outside our jobs (heavy_sccache_server.py). Fails
    open: a missing module or any error changes nothing."""
    try:
        exe = _sccache_exe(env)
        if not exe or os.name != "nt":
            return
        if os.environ.get("NUCLEOS_HEAVY_LOCAL") or os.environ.get("NUCLEOS_HEAVY_DIR"):
            return  # the broker's tests / an isolated broker: never start a real server
        here = str(Path(__file__).resolve().parent)
        if here not in sys.path:
            sys.path.insert(0, here)
        import heavy_sccache_server  # type: ignore

        heavy_sccache_server.ensure_server(env, exe)
    except Exception:
        pass


def sccache_counters(env: dict, timeout: float = 5.0) -> dict | None:
    """Server-wide hit/miss/non-cacheable totals from `sccache --show-stats`, or None on any
    failure (no sccache, timeout, bad JSON). Best effort: it must never fail a job."""
    try:
        exe = _sccache_exe(env)
        if not exe:
            return None
        out = subprocess.run([exe, "--show-stats", "--stats-format=json"], env=env,
                             capture_output=True, timeout=timeout)
        if out.returncode != 0:
            return None
        return parse_sccache_stats(out.stdout.decode("utf-8", "replace"))
    except Exception:
        return None


def parse_sccache_stats(text: str) -> dict | None:
    try:
        st = json.loads(text)
        st = st.get("stats", st)

        def total(v) -> int:
            if isinstance(v, dict):
                return sum(int(x) for x in (v.get("counts") or {}).values())
            return int(v or 0)

        return {"hits": total(st.get("cache_hits")), "misses": total(st.get("cache_misses")),
                "noncacheable": int(st.get("requests_not_cacheable") or 0)}
    except Exception:
        return None


def sccache_delta(before: dict | None, after: dict | None) -> dict:
    """Row fields for the counter change across one job. The server is shared, so with
    concurrent jobs the delta also holds their requests: read it as a per-window aggregate."""
    if not before or not after:
        return {}
    return {f"sccache_{k}": max(0, after[k] - before[k])
            for k in ("hits", "misses", "noncacheable")}


def sanitize_cargo_env(env: dict, home: str | None = None) -> dict:
    """Neutralise stale toolchain paths a cargo child would inherit: a `-B <dir>` link arg
    (RUSTFLAGS, CARGO_ENCODED_RUSTFLAGS, or rustflags in $CARGO_HOME/config.toml) naming a
    directory that does not exist, and an absolute RUSTC_WRAPPER (sccache) that is missing.
    Edits env in place and returns it. Fail-open: any doubt leaves env as it was."""
    try:
        wrapper = env.get("RUSTC_WRAPPER")
        if wrapper and os.path.isabs(wrapper) and not os.path.exists(wrapper):
            env["RUSTC_WRAPPER"] = ""
        enc = env.get("CARGO_ENCODED_RUSTFLAGS")
        if enc:
            flags, changed = _strip_stale_b(enc.split("\x1f"))
            if changed:
                env["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join(flags)
        rf = env.get("RUSTFLAGS")
        if rf:
            flags, changed = _strip_stale_b(rf.split())
            if changed:
                env["RUSTFLAGS"] = " ".join(flags)
        if enc or rf:
            return env  # these override every config tier below
        import tomllib

        home = home or env.get("CARGO_HOME") or str(Path.home() / ".cargo")
        cfg = Path(home) / "config.toml"
        if not cfg.is_file():
            cfg = Path(home) / "config"
        data = tomllib.loads(cfg.read_text(encoding="utf-8"))
        tables = [("CARGO_BUILD_RUSTFLAGS", (data.get("build") or {}).get("rustflags"))]
        for triple, t in (data.get("target") or {}).items():
            if isinstance(t, dict) and not triple.startswith("cfg("):
                key = "CARGO_TARGET_" + re.sub(r"[^A-Za-z0-9]", "_", triple).upper() + "_RUSTFLAGS"
                tables.append((key, t.get("rustflags")))
        for key, flags in tables:
            if isinstance(flags, str):
                flags = flags.split()
            if not isinstance(flags, list) or key in env:
                continue
            flags = [str(f) for f in flags]
            clean, changed = _strip_stale_b(flags)
            if changed and not any(re.search(r"\s", f) for f in clean):
                env[key] = " ".join(clean)
    except Exception:
        pass
    return env


def pool_argv(argv: list[str], verdict) -> list[str] | None:
    """The cargo argv a run leases a target-dir pool slot for: argv itself, or the cargo the
    classifier found inside a wrapper (`bash -c`, a script, a Makefile). Its CARGO_TARGET_DIR
    reaches every cargo the wrapper starts, so none of them builds into the shared default
    dir. None when the run is not a cargo one."""
    if _is_cargo(argv):
        return list(argv)
    inner = list(getattr(verdict, "cargo_argv", None) or [])
    if getattr(verdict, "via", None) and getattr(verdict, "kind", None) == "cargo"             and _is_cargo(inner):
        return inner
    return None


def _cargo_args(argv: list[str]) -> list[str]:
    """Cargo's own tokens: everything between the program and a `--`."""
    out = []
    for a in argv[1:]:
        if a == "--":
            break
        out.append(a)
    return out


def _flag_values(args: list[str], *names: str) -> list[str]:
    vals = []
    for i, a in enumerate(args):
        name, eq, val = a.partition("=")
        if name in names:
            if eq:
                vals.append(val)
            elif i + 1 < len(args):
                vals.append(args[i + 1])
    return vals


# Subcommands that take `--target-dir` (cargo's own, and nextest's under `cargo nextest`).
_TD_SUBCOMMANDS = {"build", "b", "check", "c", "test", "t", "clippy", "doc", "d", "bench",
                   "run", "r", "rustc", "rustdoc", "clean", "fix"}
_TD_NEXTEST = {"run", "r", "list", "archive"}

# Cargo subcommands that never read or write a target dir, so they lease no pool slot: no
# owner-change clean, no `last_worktree` taken over, nothing injected. WHY: a tree leaf runs
# `cargo fmt -p <crate>` through the broker before closing; leasing for it made the next build
# of the slot's real owner (the main checkout) `cargo clean -p` every workspace member and
# rebuild them (~7 min each, seen 2026-11-12 in log.jsonl). Each entry only reads manifests,
# the lockfile or the registry: `fmt` runs rustfmt on sources, `update`/`generate-lockfile`
# write Cargo.lock, `search` asks the registry, the rest print. "" is a cargo with no
# subcommand (`--version`, `--list`, `--help`). Anything not listed (`clean`, `install`,
# `package`, `publish`, `vendor`, `fetch`, plugins, aliases) keeps the lease.
_NO_TD_SUBCOMMANDS = {"", "fmt", "metadata", "tree", "locate-project", "pkgid",
                      "verify-project", "version", "help", "search", "update",
                      "generate-lockfile"}


def _cargo_subcommand(argv: list[str]) -> str | None:
    """The subcommand of a direct cargo argv, read the way `with_target_dir` reads it (a
    `+toolchain`, then flags with their values): "" when there is none, None when argv is
    not cargo. A `--` before any subcommand is returned as is, so no exemption matches it."""
    if not _is_cargo(argv):
        return None
    for i, a in enumerate(argv[1:], 1):
        if i == 1 and a.startswith("+"):
            continue
        if a == "--":
            return a
        if a.startswith("-"):
            continue
        if i > 1 and argv[i - 1] in _VALUE_FLAGS | {"-C"}:
            continue  # the value of the flag before it
        return a
    return ""


def with_target_dir(argv: list[str], td: str) -> list[str] | None:
    """argv with `--target-dir <td>` right after its subcommand, or None when argv is not a
    direct cargo call whose subcommand takes one (the caller then falls back to the env var).

    WHY a flag and not CARGO_TARGET_DIR: cargo passes its environment on to rustc, and sccache
    hashes every CARGO_* variable into its key, so the same dependency built into two pool slots
    under the env var is two misses. The flag reaches no rustc env, so the slots share hits
    (measured 2026-10-29: env var, a fresh dir each time, 0 hits; the flag, 100 %)."""
    if not _is_cargo(argv):
        return None
    i = 1
    if i < len(argv) and argv[i].startswith("+"):
        i += 1
    want = _TD_SUBCOMMANDS
    while i < len(argv):
        a = argv[i]
        if a == "--":
            return None
        if a.startswith("-"):
            i += 2 if (a in _VALUE_FLAGS or a == "-C") else 1
            continue
        if want is _TD_SUBCOMMANDS and a == "nextest":
            want = _TD_NEXTEST
            i += 1
            continue
        if a not in want:
            return None
        return [*argv[:i + 1], "--target-dir", td, *argv[i + 1:]]
    return None


def _own_profile(environ) -> str:
    return (environ.get("USERPROFILE") or os.path.expanduser("~")).replace("\\", "/").rstrip("/")


_PROFILE_PATH_RE = re.compile(
    r"[A-Za-z]:[\\/]+Users[\\/]+(?P<user>[^\\/\s\"']+)(?P<rest>(?:[\\/][^\s\"']*)?)", re.I)


def _rehome(value: str, own: str) -> tuple[str, bool]:
    """Rewrite every `X:/Users/<other>/...` path in one string to the current profile."""
    changed = False

    def sub(m):
        nonlocal changed
        if m.group(0).replace("\\", "/").lower().startswith(own.lower() + "/"):
            return m.group(0)
        if m.group(0).replace("\\", "/").lower() == own.lower():
            return m.group(0)
        changed = True
        return own + m.group("rest").replace("\\", "/")

    return _PROFILE_PATH_RE.sub(sub, value), changed


REPRO_LINK_ARG = "link-arg=-Wl,--no-insert-timestamp"


def with_reproducible_link(flags: list, triple: str) -> list:
    """`flags` plus `-C link-arg=-Wl,--no-insert-timestamp` for a windows-gnu triple.

    Why: sccache cannot cache proc-macro crates, so each target dir links its own proc-macro
    DLL. The MinGW linker stamps the build time into the PE header (TimeDateStamp, offset 128
    here). Measured 2026-12-09: serde_derive's DLL in three target dirs differed in that ONE
    byte. sccache hashes every `--extern` file, so all crates that use a proc-macro
    (serde, tokio, sqlx, ...: 53 of 303 units for nucleos-base) missed in every new target
    dir. Without the stamp the DLL is byte-identical. Same flag as in .cargo/config.toml.
    Returns a new list. Other triples, or a flag already present, are left as they were."""
    flags = list(flags)
    if "windows-gnu" in triple and REPRO_LINK_ARG not in flags:
        flags += ["-C", REPRO_LINK_ARG]
    return flags


def foreign_profile_env(environ, config_path=None) -> dict:
    """Env overrides for a user-level cargo config that names ANOTHER user's profile.

    Measured 2026-11-16 (#112): `~/.cargo/config.toml` (copied between accounts) carried
    `rustc-wrapper = C:/Users/Paulo/.../sccache.exe` and a `-B C:/Users/Paulo/.rustup/...` link
    arg while cargo ran as Dudas; the gate died inside sccache before any crate compiled. Env
    beats config, so the broker re-homes those paths to the current USERPROFILE: the wrapper (or
    none, when the re-homed file is absent) and the target rustflags (CARGO_ENCODED_RUSTFLAGS).
    Anything the caller set explicitly is left alone. Never raises: {} means "change nothing"."""
    try:
        import tomllib
        own = _own_profile(environ)
        path = Path(config_path) if config_path else (
            Path(environ.get("CARGO_HOME") or (own + "/.cargo")) / "config.toml")
        if not path.is_file():
            return {}
        cfg = tomllib.loads(path.read_text(encoding="utf-8"))
        out: dict = {}
        wrapper = (cfg.get("build") or {}).get("rustc-wrapper")
        if (isinstance(wrapper, str) and "RUSTC_WRAPPER" not in environ
                and "CARGO_BUILD_RUSTC_WRAPPER" not in environ):
            new, changed = _rehome(wrapper, own)
            if changed:
                out["CARGO_BUILD_RUSTC_WRAPPER"] = new if Path(new).is_file() else ""
        if not any(k in environ for k in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS")):
            for triple, tbl in (cfg.get("target") or {}).items():
                flags = tbl.get("rustflags") if isinstance(tbl, dict) else None
                if isinstance(flags, str):
                    flags = flags.split()
                if not isinstance(flags, list):
                    continue
                fixed = [_rehome(str(f), own) for f in flags]
                if any(c for _, c in fixed):
                    # This env var replaces every config tier's rustflags, the repo's
                    # .cargo/config.toml included, so it must carry the repo's flag too.
                    flags = with_reproducible_link([f for f, _ in fixed], str(triple))
                    out["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join(flags)
                    break
        return out
    except Exception:
        return {}


def env_target_dir_flag(argv, environ):
    """Turn an inherited target dir env var into a `--target-dir` flag on a direct cargo call.

    Why: sccache keys a compile on the environment cargo hands rustc, and the target dir
    set through the env changes that key. Measured 2026-10-31: env var gave 3 misses then 3
    misses again; the flag gave 3 misses then 3 hits. Wrappers keep the env: only a direct
    cargo call (one `with_target_dir` can place the flag on) is rewritten.

    Returns (flagged argv, env keys to remove from the child), or None to leave the call
    alone: opted out (`NUCLEOS_HEAVY_TARGET=0`), not cargo, no env dir, an explicit flag
    already present, or no place for a flag (a wrapper).
    """
    if environ.get("NUCLEOS_HEAVY_TARGET") == "0" or not _is_cargo(argv):
        return None
    td = environ.get("CARGO_TARGET_DIR") or environ.get("CARGO_BUILD_TARGET_DIR")
    if not td or _flag_values(_cargo_args(argv), "--target-dir"):
        return None
    flagged = with_target_dir(argv, td)
    if flagged is None:
        return None
    return (flagged, [k for k in ("CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR") if k in environ])


def _fp_argv(argv: list[str]) -> list[str]:
    """The argv part of the fingerprint: the subcommand, flags and their values, without a
    positional test filter or anything after `--`."""
    out, i, args, seen_sub = [], 0, _cargo_args(argv), False
    while i < len(args):
        a = args[i]
        if a.startswith("-"):
            out.append(a)
            if a in _VALUE_FLAGS and i + 1 < len(args):
                out.append(args[i + 1])
                i += 1
        elif not seen_sub:
            seen_sub = True
            out.append(a)
        # else: a positional filter, dropped
        i += 1
    return out


def resolve_crate(argv: list[str], root: str, cwd: str) -> Path | None:
    """The crate directory a cargo command builds, or None when it cannot be told."""
    found = resolve_crate_how(argv, root, cwd)
    return found[0] if found else None


def resolve_crate_how(argv: list[str], root: str, cwd: str):
    """(crate dir, named) or None. `named` is False when the crate is only the root default
    (no `-p`, no manifest, not inside src-tauri): a guess, not something the caller said."""
    if not _is_cargo(argv):
        return None
    args = _cargo_args(argv)
    sub = next((a for a in args if not a.startswith("-") and not a.startswith("+")), "")
    if sub not in FP_SUBCOMMANDS:
        return None
    rootp = Path(root)
    manifests = _flag_values(args, "--manifest-path")
    if manifests:
        m = Path(manifests[-1])
        m = m if m.is_absolute() else Path(cwd) / m
        return (m.parent, True) if m.parent.is_dir() else None
    tauri = rootp / "shell" / "src-tauri"
    rc, rt = _real(cwd), _real(tauri)
    if rc == rt or rc.startswith(rt + os.sep):
        return tauri, True
    if "--workspace" in args or "--all" in args:
        return None
    pkgs = _flag_values(args, "-p", "--package")
    if any(p not in CORE_WORKSPACE_PKGS for p in pkgs):
        return None
    core = rootp / "core"
    return (core, bool(pkgs)) if core.is_dir() else None


def _config_target_dir(path: Path) -> str | None:
    try:
        text = path.read_text(encoding="utf-8")
    except OSError:
        return None
    m = re.search(r'^\s*target-dir\s*=\s*"([^"]*)"', text, re.M)
    if not m:
        return None
    val = Path(m.group(1))
    base = path.parent.parent  # the directory that holds `.cargo`
    return str(val if val.is_absolute() else base / val)


def _dev_home() -> Path:
    """The one directory this machine's dev-only NucleOS state lives in (target pools, the staged
    daemon): NUCLEOS_DEV_HOME, else `<system drive>/nucleos-dev` on Windows, else
    `~/.local/share/nucleos-dev`.

    Owner decision, 2026-10-19: never the parent of the checkout, which holds one folder per
    project and which NucleOS had filled with pools, run copies and logs. Not under the user
    profile either: cargo cannot link under a path with a space, and `C:/Users/Some Name/` has
    one. And not the installed app's data dir: this is dev-build state, not the product's."""
    env = os.environ.get("NUCLEOS_DEV_HOME")
    if env:
        return Path(env)
    if os.name == "nt":
        return Path((os.environ.get("SystemDrive") or "C:") + "\\") / "nucleos-dev"
    xdg = os.environ.get("XDG_DATA_HOME")
    return (Path(xdg) if xdg else Path.home() / ".local" / "share") / "nucleos-dev"


def _td_root() -> Path:
    """Where the pool's target dirs (`.cargo-target-pool-<k>`) live: NUCLEOS_HEAVY_TD_ROOT,
    else the dev home."""
    env = os.environ.get("NUCLEOS_HEAVY_TD_ROOT")
    if env:
        return Path(env)
    return _dev_home()


def _own_target_dir_config(argv: list[str], root: str, cwd: str | None) -> bool:
    """The crate the child builds (its --manifest-path dir, else its cwd) has a `.cargo/config.toml`
    setting a target-dir, in its own dir or an ancestor below the repo root."""
    base = Path(cwd) if cwd else Path(root)
    mp = _flag_values(_cargo_args(argv), "--manifest-path")
    if mp:
        m = Path(mp[-1])
        m = m if m.is_absolute() else base / m
        d = m.parent
        # src-tauri owns its target dir (its own .cargo/config.toml), even where a checkout of it
        # is not on disk to be read.
        if "src-tauri" in Path(m.as_posix()).parts:
            return True
    else:
        d = base
    rootp = Path(_real(root))
    d = Path(_real(d))
    while True:
        if d == rootp:
            return False
        if _config_target_dir(d / ".cargo" / "config.toml"):
            return True
        if d.parent == d:
            return False
        d = d.parent
        if rootp not in d.parents and d != rootp:
            return False


MIN_FREE_GB_DEFAULT = 20.0  # gate_seed.py seeds from 10 GB; a debug build needs more headroom


def disk_floor_check(argv: list[str], root: str | None = None) -> str | None:
    """Free-disk preflight (#680): a cargo build/test job whose target dir sits on a drive with
    less than NUCLEOS_HEAVY_MIN_FREE_GB (default 20, 0 = off) free must not start: it died
    half-way with os error 112 / Errno 28 and corrupted the broker's own writes. Returns the
    one-line refusal, or None. NUCLEOS_HEAVY_FAKE_FREE_GB fakes the free space (tests). Fails
    open: a drive that cannot be measured never blocks."""
    try:
        tree = tree_target_dir(argv, root)
        if not tree and (not _is_cargo(argv) or _cargo_subcommand(argv) in _NO_TD_SUBCOMMANDS):
            return None
        raw = os.environ.get("NUCLEOS_HEAVY_MIN_FREE_GB")
        floor = float(raw) if raw not in (None, "") else MIN_FREE_GB_DEFAULT
        if floor <= 0:
            return None
        if tree:
            floor += tree_headroom_gb(tree)
        flagged = _flag_values(_cargo_args(argv), "--target-dir")
        td = (tree or (flagged[-1] if flagged else None) or os.environ.get("CARGO_TARGET_DIR")
              or os.environ.get("CARGO_BUILD_TARGET_DIR")
              or injected_target_dir(argv, root or os.getcwd()) or os.getcwd())
        probe = Path(td).absolute()
        while not probe.exists() and probe.parent != probe:
            probe = probe.parent
        fake = os.environ.get("NUCLEOS_HEAVY_FAKE_FREE_GB")
        free = float(fake) if fake else shutil.disk_usage(str(probe)).free / 1024 ** 3
        if free >= floor:
            return None
        drive = probe.drive or str(probe)
        return (f"heavy: only {free:.1f} GB free on {drive} (target dir {td}), below the "
                f"{floor:g} GB floor; nothing was compiled - free space or set "
                "NUCLEOS_HEAVY_MIN_FREE_GB (0 = off)")
    except Exception:
        return None


# Per-tree incremental target dir (owner-approved): the daemon sets it on the gate units of a
# tree's own worktree, never on pooled ad-hoc builds or the integration postgate, and deletes the
# dir by lifecycle. Such a build leaves the pool and sccache, which refuses incremental compiles.
TREE_TARGET_ENV = "NUCLEOS_TREE_TARGET_DIR"
TREE_TARGET_GB = 9.9  # one incremental tree dir, against ~1.9 GB for an sccache one


def tree_target_dir(argv: list[str], root: str | None = None,
                    cwd: str | None = None) -> str | None:
    """The tree's target dir when `argv` (cargo, or a wrapper with a cargo inside) must build in
    it: TREE_TARGET_ENV is set and the cargo names no target dir of its own. An inherited
    CARGO_TARGET_DIR is not its own: an outer broker or script sets that, and the tree wins."""
    td = os.environ.get(TREE_TARGET_ENV)
    if not td or os.environ.get("NUCLEOS_HEAVY_TARGET") == "0":
        return None
    try:
        cargo = list(argv)
        if not _is_cargo(cargo):
            sys.path.insert(0, str(Path(__file__).resolve().parent))
            import heavy_classify  # type: ignore

            cargo = pool_argv(argv, heavy_classify.classify(argv))
        if (not cargo or _cargo_subcommand(cargo) in _NO_TD_SUBCOMMANDS
                or _flag_values(_cargo_args(cargo), "--target-dir")
                or _own_target_dir_config(cargo, root or worktree_root(cargo),
                                          cwd or os.getcwd())):
            return None
    except Exception:
        return None
    return td


def apply_tree_env(env: dict, td: str) -> dict:
    """Make `env` build incrementally into `td` with no rustc wrapper. The wrapper is set EMPTY,
    not removed: empty beats both an inherited variable and the cargo config's `rustc-wrapper`,
    and keeps every later step (sccache pin, server start, foreign profile) from turning it
    back."""
    env.pop("CARGO_BUILD_TARGET_DIR", None)
    env["CARGO_TARGET_DIR"] = td
    env["CARGO_INCREMENTAL"] = "1"
    env["RUSTC_WRAPPER"] = env["CARGO_BUILD_RUSTC_WRAPPER"] = ""
    return env


def tree_headroom_gb(td: str) -> float:
    """Free space the tree dir still needs above the floor: its whole footprint until a build
    has created it, nothing afterwards (its bytes are already off the free figure)."""
    p = Path(td)
    built = (p / "debug").is_dir() or (p / "release").is_dir()
    return 0.0 if built else TREE_TARGET_GB


def injected_target_dir(argv: list[str], root: str, cwd: str | None = None) -> str | None:
    """Whether a cargo child that named no target dir gets one from the broker's pool: the
    root the pool dirs live in when it does, else None. WHICH pool dir is decided by a lease
    (`lease_slot`), not here."""
    if os.environ.get("NUCLEOS_HEAVY_TARGET") == "0" or not _is_cargo(argv):
        return None
    if _cargo_subcommand(argv) in _NO_TD_SUBCOMMANDS:
        return None  # it never touches a target dir: leasing one only cleans it for nothing
    if tree_target_dir(argv, root, cwd):
        return None  # the tree's own dir, not a pool slot
    if os.environ.get("CARGO_TARGET_DIR") or os.environ.get("CARGO_BUILD_TARGET_DIR"):
        return None
    if _flag_values(_cargo_args(argv), "--target-dir"):
        return None
    if _own_target_dir_config(argv, root, cwd):
        return None
    # Daemon branches (run/, job/, integration-) are pooled too. Their old exemption dates
    # from per-branch dirs; under the pool it sent them to the machine-wide default
    # `C:/Projects/.cargo-target`, shared with every other unpooled build.
    return str(_td_root())


# ------------------------------------------------------------------ target-dir pool
# WHY a pool: one `.cargo-target-<branch>` per branch grew without bound (a full debug tree
# per branch ever built) and filled the disk. A FIXED set of N dirs bounds the disk at N
# trees, and affinity keeps a worktree on the dir it built last so it stays warm.
# A slot is leased EXCLUSIVELY (two checkouts building into one target dir at once rebuild
# each other's artifacts and run binaries compiled from the other tree). Lease records live
# in the broker's state dir, never under the td root.


def _derived_slots() -> int:
    try:
        return int(_cost_mod().derived_target_slots(os.cpu_count() or 1, _td_root()))
    except Exception:
        return 6


def _auto_value(name: str, fixed: int) -> tuple[int, dict | None]:
    """(effective value, info) of an auto number: `fixed` when its mode is fixed or anything
    fails (see heavy_cost.auto_effective)."""
    try:
        hc = _cost_mod()
        if hc is not None:
            return hc.auto_effective(name, fixed, state_dir())
    except Exception:
        pass
    return fixed, None


def target_slots_fixed() -> int:
    try:
        return max(1, int(os.environ.get("NUCLEOS_HEAVY_TARGET_SLOTS") or _derived_slots()))
    except ValueError:
        return _derived_slots()


def target_slots() -> int:
    """Pool slots in use: the fixed count (NUCLEOS_HEAVY_TARGET_SLOTS, default derived), or in
    mode `auto` (config `target_slots_mode` / NUCLEOS_HEAVY_TARGET_SLOTS_MODE) the live value,
    never below the fixed count, its ceiling H(max_jobs)."""
    return _auto_value("target_slots", target_slots_fixed())[0]


def target_slots_source() -> str:
    """Where `target_slots()` read its value: `derived` (6, or 5 when the pool drive is >= 90% used) or
    `env NUCLEOS_HEAVY_TARGET_SLOTS=<raw>`."""
    raw = os.environ.get("NUCLEOS_HEAVY_TARGET_SLOTS")
    if raw:
        try:
            int(raw)
            return f"env NUCLEOS_HEAVY_TARGET_SLOTS={raw}"
        except ValueError:
            pass
    return "derived"


def _wait_split(wait_token: float, wait_slot: float) -> dict:
    """The wait fields of a row. `wait_token_s` stays the whole token+slot wait (readers such as
    heavy_watch depend on it); the split names the part spent waiting for a target slot and the
    part spent in the token queue."""
    slot = max(0.0, min(float(wait_slot), float(wait_token)))
    return {"wait_token_s": round(wait_token, 3), "wait_slot_s": round(slot, 3),
            "wait_queue_s": round(max(0.0, wait_token - slot), 3)}


def slot_dir(k: int) -> Path:
    return _td_root() / f".cargo-target-pool-{k}"


def _slot_file(directory: Path, k: int) -> Path:
    return directory / "target-slots" / f"{k}.json"


def _read_slot(directory: Path, k: int) -> dict:
    try:
        rec = json.loads(_slot_file(directory, k).read_text(encoding="utf-8"))
        return rec if isinstance(rec, dict) else {}
    except (OSError, ValueError):
        return {}


def _session_alive(rec: dict) -> bool:
    sid = rec.get("session")
    return bool(sid) and is_alive(sid, rec.get("session_ctime"))


def _slot_busy(rec: dict, session: int | None = None) -> bool:
    """Busy while its holder runs, AND while the hold-worktree session that pinned it lives:
    a gate's clippy, test and tauri steps are separate broker runs, and without the pin the
    gaps between them let another worktree take the slot, which costs the gate a clean
    rebuild (median 453s against 202s on an unswitched slot, measured 2026-10-08). The
    pinning session itself (`session`) sees its own slot as free."""
    pid = rec.get("pid")
    if bool(pid) and is_alive(pid, rec.get("ctime")):
        return True
    return _session_alive(rec) and rec.get("session") != session


def held_session() -> int | None:
    """The hold-worktree session this call runs under (its pid), or None."""
    try:
        return int(os.environ.get("NUCLEOS_HEAVY_HELD") or 0) or None
    except ValueError:
        return None


def _same_wt(a, b) -> bool:
    return bool(a) and bool(b) and _real(a) == _real(b)


def _lease_affinity_hit(lease, wt) -> bool:
    """True when the leased slot's previous owner (lease[2]) is this run's worktree. Decided
    from the lease, not from `cand`, which the lock path wipes."""
    return lease is not None and _same_wt(lease[2], wt)


def affinity_slot(directory: Path, worktree: str) -> int | None:
    """The slot this worktree used last (busy or not), or None: the only slot whose
    registry entry can be a fingerprint hit for it."""
    best = None
    for k in range(1, target_slots() + 1):
        rec = _read_slot(directory, k)
        if _same_wt(rec.get("last_worktree"), worktree):
            if best is None or float(rec.get("acquired") or 0) > best[1]:
                best = (k, float(rec.get("acquired") or 0))
    return best[0] if best else None


def try_lease_slot(directory: Path, worktree: str, only: int | None = None,
                   session: int | None = None):
    """Lease a free slot (a dead holder's lease counts as free). Affinity: this worktree's
    last slot, else the one that built its base (heavy_lineage), else a never-used one, else
    the least recently used. Returns (k, path, previous last_worktree) or None when every
    candidate is busy.

    Under a hold-worktree `session` the first lease pins the slot to that session, and every
    later call of the session gets the same slot back, even while a sibling call of the same
    session still builds in it (cargo's own lock on the target dir serialises the two)."""
    me = os.getpid()
    _, ctime = proc_identity(me)
    here = str(Path(__file__).resolve().parent)
    if here not in sys.path:
        sys.path.insert(0, here)
    import heavy_lineage  # type: ignore  # here, not at the top: a staged broker loads its own
    lineage = heavy_lineage.of(worktree)  # runs git, so before the Mutex
    with Mutex(directory):
        (directory / "target-slots").mkdir(parents=True, exist_ok=True)
        if session:
            for k in range(1, target_slots() + 1):
                rec = _read_slot(directory, k)
                if rec.get("session") == session and _session_alive(rec):
                    if only is not None and k != only:
                        return None
                    if not _slot_busy(rec, session):
                        rec.update(pid=me, ctime=ctime, worktree=worktree)
                        _write_slot(directory, k, rec)
                    return k, str(slot_dir(k)), rec.get("last_worktree")
        free = []
        for k in range(1, target_slots() + 1):
            if only is not None and k != only:
                continue
            rec = _read_slot(directory, k)
            if not _slot_busy(rec, session):
                free.append((k, rec))
        if not free:
            return None

        k, old = min(free, key=heavy_lineage.ranker(lineage, lambda w: _same_wt(w, worktree)))
        prev = old.get("last_worktree")
        new = {
            "pid": me, "ctime": ctime, "worktree": worktree, "acquired": time.time(),
            "last_worktree": worktree, "prev_worktree": prev,
            "lineage": heavy_lineage.record(lineage),
        }
        if session:
            new["session"] = session
            new["session_ctime"] = proc_identity(session)[1]
        _write_slot(directory, k, new)
    return k, str(slot_dir(k)), prev


def _write_slot(directory: Path, k: int, rec: dict) -> None:
    path = _slot_file(directory, k)
    tmp = path.with_name(f"{path.name}.{os.getpid()}.tmp")
    tmp.write_text(json.dumps(rec), encoding="utf-8")
    os.replace(tmp, path)


def any_slot_free(directory: Path, session: int | None = None) -> bool:
    return any(not _slot_busy(_read_slot(directory, k), session)
               for k in range(1, target_slots() + 1))


def release_session_slots(directory: Path, session: int) -> None:
    """Unpin every slot this hold-worktree session pinned, at the end of the session. A
    session that dies without getting here unpins itself: a dead session is not alive."""
    try:
        with Mutex(directory):
            for k in range(1, target_slots() + 1):
                rec = _read_slot(directory, k)
                if rec.get("session") == session:
                    rec.pop("session", None)
                    rec.pop("session_ctime", None)
                    _write_slot(directory, k, rec)
    except Exception as exc:
        sys.stderr.write(f"heavy: could not unpin the session's target slot: {exc}\n")


def lease_slot_wait(directory: Path, worktree: str, cap: float, session: int | None = None):
    """Blocking lease (for callers that hold no token): poll until a slot is free or `cap`
    seconds pass. Returns the lease, or None on timeout."""
    poll = _env_float("NUCLEOS_HEAVY_POLL_S", 0.5)
    t0 = time.time()
    while True:
        got = _patiently(lambda: try_lease_slot(directory, worktree, session=session), cap)
        if got is not None:
            return got
        now = time.time()
        if now - t0 >= cap:
            sys.stderr.write(f"heavy: waited {int(now - t0)}s for a free cargo target slot; "
                             "nothing was compiled - try again, re-run with the Bash tool "
                             "timeout set to 600000\n")
            return None
        NOTICE.queued("heavy: queued, waiting for a free cargo target slot\n")
        time.sleep(poll)


def release_slot(directory: Path, lease) -> None:
    """Free the lease, keeping last_worktree for affinity. Never raises."""
    if not lease:
        return
    try:
        k = lease[0]
        with Mutex(directory):
            rec = _read_slot(directory, k)
            if rec.get("pid") != os.getpid():
                return
            new = {
                "pid": None, "last_worktree": rec.get("last_worktree"),
                "acquired": rec.get("acquired"), "released": time.time(),
                "lineage": rec.get("lineage"),
            }
            if _session_alive(rec):  # the pin outlives each call of its session
                new["session"] = rec["session"]
                new["session_ctime"] = rec.get("session_ctime")
            _write_slot(directory, k, new)
    except Exception as exc:
        sys.stderr.write(f"heavy: could not release the target slot: {exc}\n")
        return
    try:
        _enforce_pool_cap(directory)
    except Exception as exc:
        sys.stderr.write(f"heavy: pool cap not enforced: {exc}\n")


# --- Pool cap -----------------------------------------------------------------------------------
# The heavy broker's pool cap and cache env, read from the daemon-written config. This lives in
# heavy.py rather than its own scripts/heavy_*.py module so nucleos.tests.yaml's broker group
# already claims it. The daemon writes `<dev home>/resources/heavy_config.json` (resource manager
# F0, task T17):
#
#     {"version": 1,
#      "pool": {"target_disk_gb": 60, "slot_cap_gb": 30},
#      "caches": {"relocate": true, "env": {"SCCACHE_DIR": "...", ...}}}
#
# Every read fails open: a missing, unreadable or malformed file (or a malformed key) gives the
# defaults for what it could not read. `enforce` frees target slots (`.cargo-target-pool-<k>`)
# over the caps; a leased slot is never touched and a link (symlink or junction) is never
# followed: the link itself is removed, never what it points at.

DEFAULT_TARGET_DISK_GB = 60
DEFAULT_SLOT_CAP_GB = 30
HEAVY_CONFIG_FILE = Path("resources") / "heavy_config.json"
SLOT_PREFIX = ".cargo-target-pool-"
GB = 1 << 30

_REPARSE_POINT = 0x400  # FILE_ATTRIBUTE_REPARSE_POINT: symlinks and junctions on Windows


def _cap_defaults() -> dict:
    return {"version": 1,
            "pool": {"target_disk_gb": DEFAULT_TARGET_DISK_GB,
                     "slot_cap_gb": DEFAULT_SLOT_CAP_GB},
            "caches": {"relocate": True, "env": {}}}


def _cap_number(value, default):
    if isinstance(value, bool) or not isinstance(value, (int, float)) or value < 0:
        return default
    return value


def load_config(dev_home: Path) -> dict:
    """The config under `dev_home`, key by key over the defaults; any error gives the default."""
    cfg = _cap_defaults()
    try:
        raw = json.loads((Path(dev_home) / HEAVY_CONFIG_FILE).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return cfg
    if not isinstance(raw, dict):
        return cfg
    pool = raw.get("pool")
    if isinstance(pool, dict):
        for key in ("target_disk_gb", "slot_cap_gb"):
            cfg["pool"][key] = _cap_number(pool.get(key), cfg["pool"][key])
    caches = raw.get("caches")
    if isinstance(caches, dict):
        if isinstance(caches.get("relocate"), bool):
            cfg["caches"]["relocate"] = caches["relocate"]
        env = caches.get("env")
        if isinstance(env, dict):
            cfg["caches"]["env"] = {k: v for k, v in env.items()
                                    if isinstance(k, str) and isinstance(v, str)}
    return cfg


def _cap_is_link(path) -> bool:
    """A symlink or a junction (any reparse point on Windows), judged without following it."""
    try:
        st = os.lstat(path)
    except OSError:
        return False
    if stat.S_ISLNK(st.st_mode):
        return True
    return bool(getattr(st, "st_file_attributes", 0) & _REPARSE_POINT)


def slot_bytes(slot_dir: Path) -> int:
    """The size of the files under `slot_dir`. Links are not followed and count nothing; a slot
    dir that is itself a link counts nothing."""
    if _cap_is_link(slot_dir):
        return 0
    total = 0
    stack = [str(slot_dir)]
    while stack:
        try:
            entries = list(os.scandir(stack.pop()))
        except OSError:
            continue
        for entry in entries:
            if _cap_is_link(entry.path):
                continue
            try:
                if entry.is_dir(follow_symlinks=False):
                    stack.append(entry.path)
                else:
                    total += entry.stat(follow_symlinks=False).st_size
            except OSError:
                continue
    return total


def _cap_remove_link(path: str) -> None:
    try:
        os.unlink(path)
    except OSError:
        os.rmdir(path)  # a directory symlink or junction on Windows


def _cap_unlink_file(path: str) -> None:
    try:
        os.unlink(path)
    except PermissionError:
        os.chmod(path, stat.S_IWRITE)  # a read-only file on Windows
        os.unlink(path)


def _cap_empty(path) -> None:
    """Delete the contents of a directory and keep the directory (a `cargo clean` equivalent for
    a slot). Every link met is unlinked, never entered."""
    for entry in list(os.scandir(path)):
        try:
            if _cap_is_link(entry.path):
                _cap_remove_link(entry.path)
            elif entry.is_dir(follow_symlinks=False):
                _cap_empty(entry.path)
                os.rmdir(entry.path)
            else:
                _cap_unlink_file(entry.path)
        except OSError:
            continue  # best effort: what is left is freed next time


def slot_dirs(td_root: Path) -> dict[int, Path]:
    """The pool's slot dirs under `td_root`, by slot number."""
    found: dict[int, Path] = {}
    try:
        entries = list(os.scandir(td_root))
    except OSError:
        return found
    for entry in entries:
        name = entry.name
        if name.startswith(SLOT_PREFIX) and name[len(SLOT_PREFIX):].isdigit():
            found[int(name[len(SLOT_PREFIX):])] = Path(entry.path)
    return found


def enforce(td_root: Path, leased: set[int], cfg: dict,
            last_used: dict[int, float] | None = None,
            claim: Callable[[int], bool] | None = None,
            unclaim: Callable[[int], None] | None = None) -> list[str]:
    """Free unleased slots over the caps; returns one line per slot emptied.

    A slot above `slot_cap_gb` is emptied; then, while the slots together exceed
    `target_disk_gb`, unleased slots are emptied least recently used first (`last_used[k]`,
    else the slot dir's mtime). Slots in `leased` and slot dirs that are links are never
    touched. `claim(k)`, when given, is asked right before a slot is emptied and a False answer
    counts the slot as leased (it was leased meanwhile); `unclaim(k)` follows every emptying."""
    pool = cfg.get("pool") or {}
    slot_cap = _cap_number(pool.get("slot_cap_gb"), DEFAULT_SLOT_CAP_GB) * GB
    budget = _cap_number(pool.get("target_disk_gb"), DEFAULT_TARGET_DISK_GB) * GB
    slots = {k: p for k, p in slot_dirs(td_root).items() if not _cap_is_link(p)}
    sizes = {k: slot_bytes(p) for k, p in slots.items()}
    actions: list[str] = []
    taken = set(leased)

    def free(k: int, why: str) -> None:
        if k in taken or sizes[k] == 0:
            return
        if claim is not None and not claim(k):
            taken.add(k)
            return
        try:
            before = sizes[k]
            _cap_empty(slots[k])
            sizes[k] = slot_bytes(slots[k])
            actions.append(f"emptied {slots[k]} ({why}; {before} -> {sizes[k]} bytes)")
        finally:
            if unclaim is not None:
                unclaim(k)

    for k in sorted(slots):
        if sizes[k] > slot_cap:
            free(k, "over the slot cap")

    def age(k: int) -> float:
        if last_used and k in last_used:
            return float(last_used[k])
        try:
            return slots[k].stat().st_mtime
        except OSError:
            return 0.0

    for k in sorted(slots, key=lambda k: (age(k), k)):
        if sum(sizes.values()) <= budget:
            break
        free(k, "over the pool budget")
    return actions


def _cap_off(value) -> bool:
    return str(value).strip().lower() in ("0", "false", "off", "no")


def cache_env(cfg: dict, environ: dict) -> dict:
    """The config's cache env minus the keys `environ` already has; {} when relocation is off
    in the config or `environ` says NUCLEOS_CACHES_RELOCATE=0."""
    caches = cfg.get("caches") or {}
    if caches.get("relocate") is False or _cap_off(environ.get("NUCLEOS_CACHES_RELOCATE", "")):
        return {}
    env = caches.get("env") or {}
    return {k: v for k, v in env.items() if k not in environ}


def project_opt_out(start: Path) -> bool:
    """The project around `start` set `resources.caches.relocate` to false in its
    `.nucleos/workflow/project.json` (nested or as a dotted key). Any error: not opted out."""
    try:
        here = Path(start).resolve()
    except OSError:
        return False
    for d in (here, *here.parents):
        path = d / ".nucleos" / "workflow" / "project.json"
        if not path.is_file():
            continue
        try:
            raw = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            return False
        if not isinstance(raw, dict):
            return False
        if raw.get("resources.caches.relocate") is False:
            return True
        res = raw.get("resources")
        caches = res.get("caches") if isinstance(res, dict) else None
        return isinstance(caches, dict) and caches.get("relocate") is False
    return False


def _enforce_pool_cap(directory: Path) -> None:
    """Empty unleased target slots over the daemon-written caps (see "Pool cap"). Runs at most
    every NUCLEOS_HEAVY_POOL_CAP_EVERY_S seconds (default 600): sizing the slots walks every
    file in them. Skipped when the state dir was overridden but the td root was not: then the
    slot records read here do not describe the slots there (a test's temp state over the
    machine's real pool), and a slot leased elsewhere would look free."""
    if os.environ.get("NUCLEOS_HEAVY_DIR") and not os.environ.get("NUCLEOS_HEAVY_TD_ROOT"):
        return
    every = _env_float("NUCLEOS_HEAVY_POOL_CAP_EVERY_S", 600.0)
    stamp = directory / "pool-cap.stamp"
    try:
        if every > 0 and time.time() - stamp.stat().st_mtime < every:
            return
    except OSError:
        pass
    stamp.write_text(str(time.time()), encoding="utf-8")
    cfg = load_config(_dev_home())
    root = _td_root()
    ks = sorted(slot_dirs(root))
    leased: set[int] = set()
    last_used: dict[int, float] = {}
    with Mutex(directory):
        for k in ks:
            rec = _read_slot(directory, k)
            if _slot_busy(rec):
                leased.add(k)
            last_used[k] = max(float(rec.get("acquired") or 0), float(rec.get("released") or 0))

    def claim(k: int) -> bool:
        # Lease the slot to this process while it is emptied, so nobody builds into it meanwhile.
        with Mutex(directory):
            rec = _read_slot(directory, k)
            if _slot_busy(rec):
                return False
            me = os.getpid()
            (directory / "target-slots").mkdir(parents=True, exist_ok=True)
            _write_slot(directory, k, {"pid": me, "ctime": proc_identity(me)[1],
                                       "last_worktree": None, "acquired": rec.get("acquired")})
        return True

    def unclaim(k: int) -> None:
        # Empty now: it ranks as never used, and no fingerprint vouches for its old artifacts.
        registry_forget(directory, _real(slot_dir(k)))
        with Mutex(directory):
            _write_slot(directory, k, {"pid": None, "last_worktree": None,
                                       "released": time.time()})

    for line in enforce(root, leased, cfg, last_used=last_used, claim=claim,
                        unclaim=unclaim):
        sys.stderr.write(f"heavy: pool cap: {line}\n")


def prepare_slot(directory: Path, lease, worktree: str, program: str, cwd: str,
                 argv: list[str] | None = None) -> None:
    """On an owner change, clean this workspace's own members out of the slot before the new
    owner builds. WHY: cargo reuses a workspace member's artifact across checkouts when no
    source is newer than it (mtime-based freshness; see scripts/test-own-cargo-target.py), so
    worktree B could run a binary compiled from worktree A's sources. Dependencies are keyed
    by content and stay. If the clean cannot be done, the whole slot dir goes."""
    _, path, prev = lease
    if not prev or _same_wt(prev, worktree):
        return  # first use, or the same worktree coming back to its own slot
    _progress_step(directory, f"cleaning the target slot after {Path(prev).name}")
    registry_forget(directory, _real(path))
    cargs = _cargo_args(argv or [])
    prof: list[str] = []
    if "--release" in cargs:
        prof = ["--release"]
    else:
        pv = _flag_values(cargs, "--profile")
        if pv:
            prof = ["--profile", pv[-1]]
    env = dict(os.environ)
    env.pop("CARGO_BUILD_TARGET_DIR", None)
    env["CARGO_TARGET_DIR"] = path
    if not os.path.dirname(program):
        program = shutil.which(program, path=env.get("PATH")) or program
    # `metadata` failing says the CALLING checkout is unreadable (or the call timed out), not
    # that the slot is bad; `clean` failing says the slot is. Each step gets a second try, and
    # only a slot whose clean keeps failing is removed whole.
    names: list[str] = []
    for _attempt in range(2):
        try:
            md = subprocess.run([program, "metadata", "--no-deps", "--format-version", "1"],
                                cwd=cwd, env=env, capture_output=True, timeout=300)
            if md.returncode == 0:
                data = json.loads(md.stdout.decode("utf-8", "replace"))
                members = set(data.get("workspace_members") or [])
                names = sorted({p.get("name") for p in data.get("packages") or []
                                if p.get("id") in members and p.get("name")})
                if names:
                    break
        except Exception:
            pass
    if not names:
        # Members unknown: drop the profile's fingerprints (every artifact becomes stale, so
        # nothing from the previous owner is reused) and keep the dependency builds.
        sys.stderr.write(f"heavy: could not list the workspace for {path}; "
                         "dropping its fingerprints\n")
        pname = prof[-1] if prof and prof[0] == "--profile" else ("release" if prof else "debug")
        pname = {"dev": "debug", "test": "debug", "bench": "release"}.get(pname, pname)
        shutil.rmtree(Path(path) / pname / ".fingerprint", ignore_errors=True)
        return
    for name in names:
        done = False
        for _attempt in range(2):
            try:
                r = subprocess.run([program, "clean", "-p", name, *prof], cwd=cwd, env=env,
                                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                   timeout=600)
                if r.returncode == 0:
                    done = True
                    break
            except Exception:
                pass
        if not done:
            sys.stderr.write(f"heavy: could not clean {path} for its new owner; removing it\n")
            shutil.rmtree(path, ignore_errors=True)
            return


def resolve_target_dir(argv: list[str], crate: Path, root: str, cwd: str,
                       injected: str | None = None) -> str:
    env = os.environ
    found = (tree_target_dir(argv, root, cwd) or env.get("CARGO_TARGET_DIR")
             or env.get("CARGO_BUILD_TARGET_DIR"))
    if not found:
        flag = _flag_values(_cargo_args(argv), "--target-dir")
        found = flag[-1] if flag else None
    if not found:
        found = injected
    if not found:
        home = Path(env.get("CARGO_HOME") or (Path.home() / ".cargo"))
        for cfg in (crate / ".cargo" / "config.toml", Path(root) / ".cargo" / "config.toml",
                    home / "config.toml"):
            found = _config_target_dir(cfg)
            if found:
                break
    if not found:
        workspace = Path(root) if _real(crate) == _real(Path(root) / "core") else crate
        found = str(workspace / "target")
    p = Path(found)
    return _real(p if p.is_absolute() else Path(cwd) / p)


def _git(root: str, *args: str) -> bytes:
    out = subprocess.run(["git", "-c", "core.quotepath=off", *args], cwd=root,
                         capture_output=True, timeout=120)
    if out.returncode != 0:
        raise RuntimeError(f"git {args[0]} failed")
    return out.stdout


def compute_fingerprint(argv: list[str], crate: Path, root: str, target_dir: str) -> str:
    return fingerprint_pair(argv, crate, root, target_dir)[0]


class _Both:
    """Feeds two hashes at once: the fingerprint, and the same input without its argv part."""

    def __init__(self) -> None:
        self.full, self.state = hashlib.sha256(), hashlib.sha256()

    def update(self, data: bytes, argv: bool = False) -> None:
        self.full.update(data)
        if not argv:
            self.state.update(data)


def fingerprint_pair(argv: list[str], crate: Path, root: str,
                     target_dir: str) -> tuple[str, str]:
    """(fingerprint, state). The state is everything the fingerprint covers but the argv: runs
    at one state differ only in what they asked cargo for, and each one's artifacts stay valid
    beside the others'. The fingerprint is the same digest it was before the split."""
    rel = os.path.relpath(_real(crate), _real(root)).replace("\\", "/")
    if rel.startswith(".."):
        raise ValueError("crate outside the worktree")
    paths = [rel, "Cargo.toml", "Cargo.lock", "rust-toolchain.toml", ".cargo", "scripts"]
    h = _Both()
    h.update(_git(root, "rev-parse", "HEAD").strip())
    h.update(b"\0diff\0")
    h.update(_git(root, "diff", "HEAD", "--binary", "--no-ext-diff", "--", *paths))
    h.update(b"\0untracked\0")
    names = _git(root, "ls-files", "-z", "--others", "--exclude-standard", "--", *paths)
    for name in sorted(n for n in names.split(b"\0") if n):
        h.update(name + b"\0")
        try:
            h.update(Path(root, name.decode("utf-8", "surrogateescape")).read_bytes())
        except OSError:
            pass
        h.update(b"\0")
    h.update(b"\0argv\0" + json.dumps(_fp_argv(argv)).encode("utf-8"), argv=True)
    envs = {k: v for k, v in os.environ.items()
            if k == "RUSTFLAGS" or k.startswith(("CARGO_PROFILE_", "CARGO_FEATURES"))}
    h.update(b"\0env\0" + json.dumps(envs, sort_keys=True).encode("utf-8"))
    h.update(b"\0target\0" + target_dir.encode("utf-8"))
    return h.full.hexdigest(), h.state.hexdigest()


def _td_path(directory: Path, target_dir: str) -> Path:
    key = hashlib.sha256(target_dir.encode("utf-8")).hexdigest()[:24]
    return directory / "td" / (key + ".json")


# How many fingerprints a target dir keeps for its current state (one per argv run there).
REGISTRY_KEEP = 16


def _registry_read(directory: Path, target_dir: str) -> dict:
    try:
        rec = json.loads(_td_path(directory, target_dir).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}
    return rec if isinstance(rec, dict) else {}


def registry_hit(directory: Path, target_dir: str, fingerprint: str, worktree: str) -> bool:
    """The target dir was last written by this worktree, and a run there since its current
    state began had exactly this fingerprint."""
    rec = _registry_read(directory, target_dir)
    prints = rec.get("fingerprints")
    known = prints if isinstance(prints, list) else [rec.get("fingerprint")]
    return fingerprint in known and _real(rec.get("worktree", "")) == _real(worktree)


def registry_write(directory: Path, target_dir: str, fingerprint: str, worktree: str,
                   state: str | None = None) -> None:
    """Register a run. Same worktree and same state: its fingerprint joins the ones already
    there (measured 2026-10-22: with one entry per target dir, a `test --lib` rerun after a
    clippy in an unchanged tree missed and queued minutes at full weight). Anything else
    starts the list over: a new state rebuilt what the old entries vouched for, and a revert
    to an earlier state does not un-rebuild it."""
    path = _td_path(directory, target_dir)
    path.parent.mkdir(parents=True, exist_ok=True)
    prints = [fingerprint]
    old = _registry_read(directory, target_dir)
    if (state is not None and old.get("state") == state
            and _real(old.get("worktree", "")) == _real(worktree)
            and isinstance(old.get("fingerprints"), list)):
        prints = [f for f in old["fingerprints"] if f != fingerprint][-(REGISTRY_KEEP - 1):]
        prints.append(fingerprint)
    tmp = path.with_name(f"{path.name}.{os.getpid()}.tmp")
    tmp.write_text(json.dumps({"fingerprint": fingerprint, "fingerprints": prints,
                               "state": state, "worktree": worktree,
                               "target_dir": target_dir}), encoding="utf-8")
    os.replace(tmp, path)


def _ensure_disk_floor(directory: Path, lease, headroom_gb: float | None = None) -> None:
    """Reclaim pool disk below the free-space floor (heavy_disk.py); `headroom_gb` is the room a
    run outside the pool needs on top of it. Fail-open."""
    try:
        here = str(Path(__file__).resolve().parent)
        if here not in sys.path:
            sys.path.insert(0, here)
        import heavy_disk  # type: ignore

        heavy_disk.ensure_floor(directory, lease, globals(), headroom_gb=headroom_gb)
    except Exception as exc:
        sys.stderr.write(f"heavy: disk floor check skipped: {exc}\n")


def registry_forget(directory: Path, target_dir: str) -> None:
    try:
        _td_path(directory, target_dir).unlink()
    except OSError:
        pass


def _log_argv(argv: list[str]) -> list[str]:
    words = [w if len(w) <= LOG_ARGV_CHARS else w[:LOG_ARGV_CHARS] + "…" for w in argv]
    if len(words) > LOG_ARGV_WORDS:
        words = words[:LOG_ARGV_WORDS] + [f"…(+{len(argv) - LOG_ARGV_WORDS})"]
    return words


def _norm_td(p) -> str:
    """One spelling for a target dir: `C:/x/./` and `c:\\x` are the same directory."""
    return os.path.normcase(os.path.normpath(str(p)))


def _holder_line(holder: dict, est) -> str:
    """Who holds a worktree lock, for the messages of a caller that has to wait for it."""
    argv = " ".join(_log_argv([str(a) for a in (holder.get("argv") or [])]))[:160]
    try:
        age = int(time.time() - float(holder.get("acquired") or time.time()))
    except (TypeError, ValueError):
        age = 0
    line = (f"pid {holder.get('pid')}, agent {holder.get('agent') or 'none'}, "
            f"`{argv}`, running {age}s")
    if est is not None and est > 0:
        line += f", estimated {int(est)}s more"
    return line


def _holder_estimate(directory: Path, holder: dict) -> float | None:
    """Seconds the holder's command still has to run, from the median of its earlier
    finished runs in the log, less its age so far. None without such history."""
    try:
        want = _log_argv([str(a) for a in (holder.get("argv") or [])])
        runs = []
        path = directory / "log.jsonl"
        if not path.exists() or not want:
            return None
        for line in path.read_bytes().decode("utf-8", "replace").splitlines():
            try:
                row = json.loads(line)
            except ValueError:
                continue
            if not isinstance(row, dict) or row.get("argv") != want:
                continue
            if row.get("exit") in (EXIT_QUEUE_TIMEOUT, EXIT_STALLED, None) or row.get("preempted"):
                continue
            try:
                run_s = float(row.get("run_s") or 0)
            except (TypeError, ValueError):
                continue
            if run_s > 0:
                runs.append(run_s)
        if not runs:
            return None
        age = time.time() - float(holder.get("acquired") or time.time())
        return statistics.median(runs) - age
    except Exception:
        return None


def _cost_mod():
    """The cost model (scripts/heavy_cost.py), or None: it must never stop a run."""
    try:
        here = str(Path(__file__).resolve().parent)
        if here not in sys.path:
            sys.path.insert(0, here)
        import heavy_cost  # type: ignore

        return heavy_cost
    except Exception:
        return None


def _admission_snapshot(directory: Path, rec: dict) -> dict | None:
    """Queue depth and jobs already running at the instant the token was granted, for the
    job's metric line. Two plain listdirs, no lock, never raises: None when unreadable."""
    try:
        adm = rec.get("adm") or {}
        held_n = adm.get("held_n")
        if not isinstance(held_n, int):
            held_n = max(0, len(os.listdir(directory / "held")) - 1)  # minus this job
        return {"queue_depth": len(os.listdir(directory / "queue")), "held_n": held_n}
    except Exception:
        return None


def _logs_mod():
    """Log rotation, slow-event sampling and the job metric line (scripts/heavy_logs.py), or
    None: it must never stop a run."""
    try:
        here = str(Path(__file__).resolve().parent)
        if here not in sys.path:
            sys.path.insert(0, here)
        import heavy_logs  # type: ignore

        return heavy_logs
    except Exception:
        return None


def _append_bytes(path: Path, data: bytes, *cap_env: str) -> None:
    """One whole-line append to a state log, rotated by size first (>8 MiB: `.1`, keep 3)."""
    def _write(p: Path, d: bytes) -> bool:
        return os.name == "nt" and _append_whole_nt(p, d)

    hl = _logs_mod()
    if hl is not None:
        hl.append_rotating(path, data, writer=_write, cap=hl.max_bytes(*cap_env))
        return
    if not _write(path, data):
        fd = os.open(str(path), os.O_WRONLY | os.O_APPEND | os.O_CREAT
                     | getattr(os, "O_BINARY", 0), 0o666)
        try:
            os.write(fd, data)
        finally:
            os.close(fd)


ANOMALY_REPORT_EVERY_S = 3600.0


def _anomaly_report(adir: Path, message: str) -> None:
    """Leave one line in `anomalies/trigger.status` when the detector cannot run (file missing or
    spawn refused), at most once per ANOMALY_REPORT_EVERY_S (the file's mtime is the rate limit).
    Observation only: never raises and never prints."""
    try:
        path = adir / "trigger.status"
        try:
            if time.time() - path.stat().st_mtime < ANOMALY_REPORT_EVERY_S:
                return
        except FileNotFoundError:
            pass
        stamp = time.strftime("%Y-%m-%dT%H:%M:%S", time.localtime())
        path.write_text(f"{stamp} {message}\n", encoding="utf-8")
    except Exception:
        pass


def _anomaly_trigger(directory: Path, row: dict) -> None:
    """Spawn a detached `dev_anomalies.py tick` at most once per machine per ~15 minutes.
    Hot path is one stat of anomalies/last_tick. The lock is never released here: the spawned
    tick removes it as its last step (the trigger never waits), and tick itself refreshes
    last_tick. A stale lock (>300 s) is replaced. Silent and never raises."""
    lock = None
    try:
        if row.get("exit") == 75 or os.environ.get("NUCLEOS_DEV_ANOMALIES") == "0":
            return
        adir = directory / "anomalies"
        try:
            if time.time() - os.stat(str(adir / "last_tick")).st_mtime < 900:
                return
        except FileNotFoundError:
            pass
        adir.mkdir(parents=True, exist_ok=True)
        lock = adir / "tick.lock"
        flags = os.O_CREAT | os.O_EXCL | os.O_WRONLY
        fd = None
        for attempt in range(2):
            try:
                fd = os.open(str(lock), flags)
                break
            except FileExistsError:
                if attempt == 1:
                    return
                try:
                    if time.time() - lock.stat().st_mtime <= 300:
                        return
                    lock.unlink()
                except FileNotFoundError:
                    pass
        if fd is None:
            return
        os.close(fd)
        errf = None
        try:
            errp = adir / "tick.err"
            try:
                if errp.stat().st_size > 64 * 1024:
                    errp.unlink()
            except FileNotFoundError:
                pass
            errf = open(str(errp), "ab")
        except Exception:
            errf = None
        kw: dict = {"stdin": subprocess.DEVNULL, "stdout": subprocess.DEVNULL,
                    "stderr": errf if errf is not None else subprocess.DEVNULL, "close_fds": True}
        script = Path(__file__).resolve().parent / "dev_anomalies.py"
        argv = [sys.executable, str(script), "tick"]
        if not script.is_file():
            _anomaly_report(adir, f"detector missing: {script}")
            try:
                lock.unlink()
            except Exception:
                pass
            if errf is not None:
                try:
                    errf.close()
                except Exception:
                    pass
            return
        try:
            if os.name == "nt":
                # DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW leave the parent's
                # Job Object, so a kill-on-close job (daemon, tool shell) killed the tick when this
                # broker exited. CREATE_BREAKAWAY_FROM_JOB leaves it; a job that forbids breakaway
                # makes Popen raise, so retry once without it.
                base = 0x8 | 0x200 | 0x08000000
                try:
                    subprocess.Popen(argv, creationflags=base | 0x01000000, **kw)
                except Exception:
                    subprocess.Popen(argv, creationflags=base, **kw)
            else:
                subprocess.Popen(argv, start_new_session=True, **kw)
        except Exception as exc:
            _anomaly_report(adir, f"detector spawn failed: {type(exc).__name__}: {exc}")
            try:
                lock.unlink()
            except Exception:
                pass
        finally:
            if errf is not None:
                try:
                    errf.close()
                except Exception:
                    pass
    except Exception:
        pass


def append_log(row: dict, directory: Path) -> None:
    """Append one row in ONE write that lands whole: with several brokers finishing at once,
    buffered text-mode writes (split at the buffer size) interleaved their rows."""
    if _SRC_STATE is not None:
        row.setdefault("src_state", _SRC_STATE)
    row.setdefault("slots", target_slots())
    lane_rec = _lane_row(row, directory)
    try:
        directory.mkdir(parents=True, exist_ok=True)
        path = directory / "log.jsonl"
        data = (json.dumps(row) + "\n").encode("utf-8")
        _append_bytes(path, data)
    except Exception as exc:
        sys.stderr.write(f"heavy: could not write the log: {exc}\n")
    if lane_rec is not None and lane_rec.get("tree"):
        _lane_beat(directory, touch=lane_rec["tree"], done_pid=os.getpid())


class DenialLog:
    """Rate-limited record of dynamic-admission denials in `denials.jsonl`: one row when the
    set of reasons (`adm["why"]`) changes, otherwise at most one every `every_s` seconds."""

    def __init__(self, directory: Path, every_s: float = 30.0) -> None:
        self.directory = Path(directory)
        self.every_s = every_s
        self._last_why = None
        self._last_ts = None

    def note(self, cls, adm: dict, now: float | None = None) -> bool:
        try:
            now = time.time() if now is None else now
            why = tuple(sorted(adm.get("why") or []))
            if (why == self._last_why and self._last_ts is not None
                    and now - self._last_ts < self.every_s):
                return False
            row = {"ts": now, "cls": cls, "held_n": adm.get("held_n"), "adm": adm}
            self.directory.mkdir(parents=True, exist_ok=True)
            path = self.directory / "denials.jsonl"
            data = (json.dumps(row) + "\n").encode("utf-8")
            # Rotated by size (8 MiB, keep 3; the env cap still overrides) before the append.
            _append_bytes(path, data, "NUCLEOS_HEAVY_DENIALS_MAX_BYTES")
            self._last_why = why
            self._last_ts = now
            return True
        except Exception:
            return False


def _append_whole_nt(path: Path, data: bytes) -> bool:
    """FILE_APPEND_DATA without FILE_WRITE_DATA: the kernel positions every write at the
    current end of file itself, so two writers cannot overwrite each other. False on any
    failure, and the caller falls back to os.write."""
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
            ok = k32.WriteFile(h, data, len(data), ctypes.byref(written), None)
            return bool(ok)  # a short write to a file is not a thing; never write twice
        finally:
            k32.CloseHandle(h)
    except Exception:
        return False


def _int_prio(value, default=1) -> int:
    try:
        return max(VIP_PRIO, min(WARM_PRIO, int(value)))
    except (TypeError, ValueError):
        return default


def parse_args(args: list[str]):
    """Options, then an optional `--`, then argv. A missing `--` is accepted: the first
    token that is not a known option starts the argv (PowerShell 5.1 can swallow it)."""
    opts = {"prio": None, "agent": None, "kind": "auto", "wait-max": None}
    i = 0
    while i < len(args):
        a = args[i]
        if a == "--":
            i += 1
            break
        name, eq, val = a.partition("=")
        if name in ("--prio", "--agent", "--kind", "--wait-max"):
            if eq:
                opts[name[2:]] = val
                i += 1
            elif i + 1 < len(args):
                opts[name[2:]] = args[i + 1]
                i += 2
            else:
                i += 1
            continue
        break
    return opts, args[i:]


def _warm_should_yield(directory: Path, lock_hash: str | None) -> bool:
    """Should a RUNNING warm give way? Yes when a real (better than warm priority) request
    waits on the worktree lock it holds, or when the next request in the queue is a real one
    that does not fit beside it."""
    with Mutex(directory):
        if lock_hash:
            _, wdir = _lock_paths(directory, lock_hash)
            if any(_wkey(f)[0] < WARM_PRIO for f, _ in _entries(wdir, reap=False)):
                return True
        items = _entries(directory / "queue")
        if not items:
            return False
        head = _queue_order(items, directory)[0]
        if _effective_prios(directory, items).get(head[0].name, WARM_PRIO) >= WARM_PRIO:
            return False
        me = str(os.getpid())
        others = sum(int(r.get("weight") or 1) for f, r in _entries(directory / "held")
                     if f.name != me)
        mine = sum(int(r.get("weight") or 1) for f, r in _entries(directory / "held")
                   if f.name == me)
        need = int(head[1].get("weight") or 1)
        # Stopping this warm must actually make room: if the head still would not fit with
        # the warm gone, killing it only wastes its work.
        return others + mine + need > capacity() and others + need <= capacity()


_PREEMPTED = object()  # `_broker_attempt` stopped a running warm for a real request


def cap_prefix() -> str:
    """`--agent` prefix the per-kind cap counts; "" (NUCLEOS_HEAVY_CAP_PREFIX=) turns it off."""
    return os.environ.get("NUCLEOS_HEAVY_CAP_PREFIX", DEFAULT_CAP_PREFIX)


def cap_max() -> int:
    """Most concurrent brokers one prefix may have in flight; 0 turns the cap off. In mode `auto`
    (config `cap_max_mode` / NUCLEOS_HEAVY_CAP_MAX_MODE) it follows the effective suite_cap - 1,
    never below the fixed value: the last suite place stays free for the gate."""
    fx = cap_max_fixed()
    try:
        hc = _cost_mod()
        if fx > 0 and hc is not None and hc.auto_mode("cap_max") == "auto":
            return max(fx, hc.suite_cap() - 1)
    except Exception:
        pass
    return fx


def cap_max_fixed() -> int:
    try:
        return max(0, int(os.environ.get("NUCLEOS_HEAVY_CAP_MAX", DEFAULT_CAP_MAX)))
    except ValueError:
        return DEFAULT_CAP_MAX


def cap_applies(agent) -> bool:
    return bool(agent) and bool(cap_prefix()) and cap_max() > 0 and agent.startswith(cap_prefix())


def acquire_cap(directory: Path, agent: str, wait_cap: float) -> tuple[bool, float]:
    """Take one of the `cap_max()` in-flight places of this agent prefix, waiting up to
    `wait_cap` seconds. A place is a `cap/<pid>` record, reaped when its owner dies. The cap is
    separate from the token queue on purpose: a capped request waits BEFORE queueing, so it
    never sits at the head of the queue blocking a gate behind it. Returns (taken, waited_s)."""
    cap_dir = directory / "cap"
    me = os.getpid()
    _, ctime = proc_identity(me)
    poll = _env_float("NUCLEOS_HEAVY_POLL_S", 0.5)
    t0 = time.time()
    while True:
        with _WaitMutex(directory, wait_cap):
            cap_dir.mkdir(parents=True, exist_ok=True)
            mine = [r for _, r in _entries(cap_dir)
                    if str(r.get("agent") or "").startswith(cap_prefix())]
            if len(mine) < cap_max():
                (cap_dir / str(me)).write_text(
                    json.dumps({"pid": me, "ctime": ctime, "agent": agent}), encoding="utf-8")
                return True, time.time() - t0
        if time.time() - t0 >= wait_cap:
            return False, time.time() - t0
        NOTICE.queued(f"heavy: queued, waiting for one of {cap_max()} in-flight places for "
                      f"agents named {cap_prefix()}*\n")
        time.sleep(poll)


def release_cap(directory: Path) -> None:
    try:
        _unlink(directory / "cap" / str(os.getpid()))
    except OSError:
        pass


def _broker_dead(exc: Exception) -> int:
    """Say that the broker, not a deadline, ended the wait. The command never runs: outside the
    budget is exactly where it must not go while the broker cannot count it."""
    sys.stderr.write(
        f"heavy: BROKER DEAD (exit {EXIT_BROKER_DEAD}, infra, not a build or test failure): "
        f"{exc}; nothing was compiled. Check `heavy.py status` and the `.mutex` entry in the "
        "broker state dir.\n")
    return EXIT_BROKER_DEAD


def leaf_run(args: list[str]) -> int:
    """`broker_run` behind the leaf limits (scripts/heavy_leaf.py). Fail-open."""
    try:
        here = str(Path(__file__).resolve().parent)
        if here not in sys.path:
            sys.path.insert(0, here)
        import heavy_leaf  # type: ignore
    except Exception:
        return broker_run(args)
    opts, argv = parse_args(args)
    agent = opts["agent"] or os.environ.get("NUCLEOS_HEAVY_AGENT")
    return heavy_leaf.gate(agent, argv, state_dir, lambda: broker_run(args))


def broker_run(args: list[str], held: bool = False) -> int:
    """The per-kind cap around `_broker_run`: at most `cap_max()` brokers whose `--agent` starts
    with `cap_prefix()` are in flight at once, so one target slot stays free for the gate.
    Fail-open: a cap that cannot be read or written never blocks the command. A nested call
    (under a token or a held worktree) takes no second place; its parent has one."""
    directory = None
    NOTICE.reset()
    try:
        opts, argv = parse_args(args)
        agent = opts["agent"] or os.environ.get("NUCLEOS_HEAVY_AGENT")
        if (argv and cap_applies(agent) and not held and os.environ.get("NUCLEOS_HEAVY") != "0"
                and not os.environ.get("NUCLEOS_HEAVY_TOKEN")
                and not os.environ.get("NUCLEOS_HEAVY_HELD")):
            directory = state_dir()
            directory.mkdir(parents=True, exist_ok=True)
            took, waited = acquire_cap(
                directory, agent, wait_max_s(opts["wait-max"], opts["agent"]))
            if not took:
                directory = None
                sys.stderr.write(
                    f"heavy: {int(waited)}s waiting for one of {cap_max()} in-flight places for "
                    f"agents named {cap_prefix()}*; nothing was compiled - try again, re-run "
                    "with the Bash tool timeout set to 600000\n")
                return EXIT_QUEUE_TIMEOUT
    except BrokerDead as exc:
        return _broker_dead(exc)
    except Exception:
        directory = None
    try:
        return _broker_run(args, held)
    finally:
        if directory is not None:
            release_cap(directory)


def _broker_run(args: list[str], held: bool = False) -> int:
    """One attempt, or several: a warm that a real request preempted queues again behind it,
    within the wait it was given at the start."""
    deadline = None
    while True:
        code = _broker_attempt(args, held, deadline)
        if code is not _PREEMPTED:
            return code
        opts, _ = parse_args(args)
        if deadline is None:
            deadline = time.time() + wait_max_s(opts["wait-max"], opts["agent"])
        if time.time() >= deadline:
            return EXIT_QUEUE_TIMEOUT
        time.sleep(_env_float("NUCLEOS_HEAVY_POLL_S", 0.5))


START_MARKER_ENV = "NUCLEOS_START_MARKER"
START_GUARD_ENV = "NUCLEOS_START_GUARD"
# How long an admitted command waits for the executor's removal guard to drop before it spawns
# anyway (NUCLEOS_START_GUARD_WAIT_S). The guard only outlives a removal that is still running.
START_GUARD_WAIT_S = 1800.0


def _touch(path: str) -> None:
    os.makedirs(os.path.dirname(path) or ".", exist_ok=True)
    os.close(os.open(path, os.O_WRONLY | os.O_CREAT, 0o644))


def mark_seen(held: bool = False) -> None:
    """Tell the verify executor this command is queued: `<NUCLEOS_START_MARKER>.seen`. Until the
    command is admitted nothing of it uses the unit's warm dir, so the executor may remove it. A
    session that only holds the worktree (`hold-worktree`) is not a command and writes nothing.
    Fail-open: no variable or no write means the executor keeps the dir pinned, as before."""
    base = os.environ.get(START_MARKER_ENV)
    if held or not base:
        return
    try:
        _touch(base + ".seen")
    except Exception:
        pass


def _guard_up(guard: str) -> bool:
    """The executor's sweep is still deciding about, or removing, the warm dir: the guard file
    exists and the process that raised it is alive. The content is `<pid>` or `<pid> <creation
    time>`; with a creation time a reused pid is not the daemon. A guard a dead daemon left behind
    does not count."""
    if not os.path.exists(guard):
        return False
    try:
        parts = Path(guard).read_text().split()
        pid = int(parts[0])
        ctime = int(parts[1]) if len(parts) > 1 else None
    except (OSError, ValueError, IndexError):
        return True  # being written or deleted right now: assume it is up
    return is_alive(pid, ctime)


def mark_started(held: bool = False) -> int | None:
    """Tell the verify executor this command is admitted, before it spawns anything: create
    `<NUCLEOS_START_MARKER>.started`, THEN wait while the removal guard exists. The sweep creates
    the guard and THEN looks for `.started`, so whichever file is created second sees the other:
    either the sweep keeps the dir, or this call returns only after the sweep finished with it
    (the command then recreates what it needs). Fail-open: when `.started` cannot be written the
    `.seen` mark is withdrawn, so the executor keeps the dir pinned rather than think it queued.
    Returns None to go on and spawn, or EXIT_QUEUE_TIMEOUT (retry) when the command must not run:
    the guard is still up at the deadline, or neither marker could be written or withdrawn."""
    base = os.environ.get(START_MARKER_ENV)
    if held or not base:
        return None
    try:
        _touch(base + ".started")
    except Exception:
        try:
            os.unlink(base + ".seen")
        except FileNotFoundError:
            pass
        except OSError:
            return EXIT_QUEUE_TIMEOUT  # still looks queued, and would run under a removal
        return None
    guard = os.environ.get(START_GUARD_ENV)
    if not guard:
        return None
    try:
        deadline = time.time() + _env_float("NUCLEOS_START_GUARD_WAIT_S", START_GUARD_WAIT_S)
        while time.time() < deadline and _guard_up(guard):
            time.sleep(0.05)
        if _guard_up(guard):
            return EXIT_QUEUE_TIMEOUT
    except Exception:
        pass
    return None


def _spawn_failed(argv: list[str], exc: BaseException) -> int:
    """Report that the wrapped program could not be started; the caller returns the code."""
    sys.stderr.write(f"{SPAWN_FAILED_MARKER}{argv[0]}: {exc}\n")
    sys.stderr.flush()
    return EXIT_SPAWN_FAILED


def _broker_attempt(args: list[str], held: bool = False, deadline: float | None = None):
    opts, argv = parse_args(args)
    if not argv:
        sys.stderr.write("heavy: no command given\n")
        return 2
    # A hold-worktree session builds nothing itself: each cargo call inside it resolves the
    # tree dir on its own.
    tree = None if held else tree_target_dir(argv)
    refusal = disk_floor_check(argv)
    if refusal and tree:  # free pool slots may make the room a tree dir needs
        _ensure_disk_floor(state_dir(), None, tree_headroom_gb(tree))
        refusal = disk_floor_check(argv)
    if refusal:
        sys.stderr.write(refusal + "\n")
        return EXIT_QUEUE_TIMEOUT  # transient: the gate requeues the unit instead of failing it
    env = None
    warm = os.environ.get("NUCLEOS_HEAVY_WARM") == "1"

    if os.environ.get("NUCLEOS_HEAVY") == "0":
        stop = mark_started(held)
        if stop is not None:
            return stop
        if tree:
            env = apply_tree_env(dict(os.environ), tree)
        try:
            code, _ = run_child(argv, env, None)
        except OSError as exc:
            return _spawn_failed(argv, exc)
        return code

    cplan = _cache_plan(argv, held)
    if cplan.hit is not None:
        return _cache_hit(cplan, argv, opts)
    row: dict = {}
    job = None
    holding = False
    lock_hash = None
    directory = None
    nested = bool(os.environ.get("NUCLEOS_HEAVY_TOKEN"))
    in_held = bool(os.environ.get("NUCLEOS_HEAVY_HELD"))
    t_start = time.time()
    _LANE_REQ.clear()
    fp = None  # (crate dir, target dir, fingerprint) once computed
    hit = False
    light = False  # admitted through the light lane (light/<pid>, no token)
    lease = None  # (k, slot dir, previous owner) of a leased target-dir pool slot
    adm_snap = None  # queue depth and held count at the moment the token was granted
    root = None
    mark_seen(held)
    try:
        if held:
            # hold-worktree: the session's priority is --prio, default 0. The env's priority is
            # ignored except VIP: the daemon sets it for postgate/bisect units, whose gate is
            # held through `hold-worktree` without a --prio, and must not wait behind the queue.
            env_prio = _int_prio(os.environ.get("NUCLEOS_HEAVY_PRIO"), 0)
            prio = _int_prio(opts["prio"], env_prio if env_prio == VIP_PRIO else 0)
        else:
            prio = _int_prio(opts["prio"] or os.environ.get("NUCLEOS_HEAVY_PRIO"), 1)
        weight, kind = 1, opts["kind"] or "auto"
        verdict = None
        try:
            sys.path.insert(0, str(Path(__file__).resolve().parent))
            import heavy_classify  # type: ignore

            verdict = heavy_classify.classify(argv)
            if verdict.weight:
                weight = verdict.weight
            if kind == "auto":
                kind = verdict.kind or "auto"
        except Exception:
            pass  # fail-open: unclassified, admitted anyway
        if opts["kind"] == "cargo":
            weight = max(int(weight), 2)  # an explicit cargo request is a cargo-weight one
        weight = max(1, min(int(weight), capacity()))
        agent = opts["agent"] or os.environ.get("NUCLEOS_HEAVY_AGENT")
        directory = state_dir()
        directory.mkdir(parents=True, exist_ok=True)
        _warm_evict(directory, True)  # disk floor: free warm dirs before admitting
        wait_token = wait_lock = wait_slot = 0.0
        cap = wait_max_s(opts["wait-max"], opts["agent"])
        if deadline is not None:
            cap = max(0.0, min(cap, deadline - time.time()))
        arrival = None
        _, ctime = proc_identity(os.getpid())
        branch = _git_branch(os.getcwd())
        rec = {
            "pid": os.getpid(), "ctime": ctime, "weight": weight, "prio": prio,
            "agent": agent, "worktree": os.getcwd(), "argv": argv, "branch": branch or None,
            "tree": _request_tree(branch),
        }
        rec.update(_gate_reserve())
        _LANE_REQ.update(rec=rec, t_enq=int(t_start * 1000))
        lane_admit = _sibling_mod("heavy_lane_admit")
        if lane_admit is not None:  # before the beat below records this request
            lane_admit.mark_request(directory, rec, [
                r for sub in ("queue", "held")
                for _, r in _entries(directory / sub, reap=False)])
        _lane_beat(directory, own=rec, touch=rec["tree"])
        # Claude Code exports its session id to every command it runs; heavy_watch turns it
        # into the session's title. Absent for a terminal, the daemon's own gates, CI.
        session = os.environ.get("CLAUDE_CODE_SESSION_ID")
        if session:
            rec["session"] = session
        try:
            hc = _cost_mod()
            filtered = bool(verdict and verdict.filtered)
            costs = hc.load_costs(directory)
            rec["cls"] = hc.class_key(argv, filtered, True)
            rec["pred_cores"], rec["pred_mem_mb"] = hc.predict(costs, rec["cls"], weight)
            # Opt-in (BIG_MEM_MB): a class past the threshold takes capacity - 1, so it never
            # overlaps another one but a go/npm/tsc still fits beside it.
            if rec["pred_mem_mb"] >= _env_float("NUCLEOS_HEAVY_BIG_MEM_MB", BIG_MEM_MB):
                weight = max(weight, capacity() - 1)
                rec["weight"] = weight
            # Whether a cargo run compiles is only known once it ends, and admission has to
            # assume it will. Keep what the other class predicts, from the same table, so the
            # row is scored against the class it lands in.
            alt = hc.class_key(argv, filtered, False)
            if alt != rec["cls"]:
                rec["pred_alt"] = [alt, *hc.predict(costs, alt, weight)]
        except Exception:
            pass
        if in_held:
            try:  # its queue entry inherits the priority of whoever waits on that session's lock
                rec["held_by"] = int(os.environ["NUCLEOS_HEAVY_HELD"])
            except (KeyError, ValueError):
                pass
        # A cargo run needs the lock of its worktree and takes it at admission, together with
        # the token: while it queues it holds neither. A hold-worktree session takes the lock
        # here; a session already inside a held worktree or under a token holder does not.
        # Only an explicit `--kind cargo` asks for the lock: a kind the classifier inferred does
        # not (test_heavy_queue.py runs classified cargo commands in one worktree, side by
        # side, and expects them to share the machine budget rather than serialise).
        crate, named = None, False
        inject = None
        stripped: dict[str, str] = {}  # env vars moved to a flag; restored if the fallback re-runs
        pool = False  # eligible for a leased pool dir
        cargo_argv = None
        try:
            cargo_argv = pool_argv(argv, verdict)
            if kind in ("cargo", "auto") and cargo_argv:
                # hold-worktree itself leases no slot: nested cargo calls lease their own.
                pool = (not held and injected_target_dir(
                    cargo_argv, root or worktree_root(argv), os.getcwd()) is not None)
        except Exception:
            pool = False
        wt = None
        if pool:
            try:
                wt = worktree_root(argv)
            except Exception:
                pool = False
        if not nested and not in_held and not held and kind in ("cargo", "auto"):
            # A cargo build/test of a crate we can name shares that worktree's target dir
            # state, so it is serialised by the worktree lock as well.
            try:
                root = worktree_root(argv)
                found = resolve_crate_how(argv, root, os.getcwd())
                crate, named = found if found else (None, False)
            except Exception:
                root = crate = None
        # The lock is for a crate the caller NAMED; a bare `cargo test` at the root only gets
        # a fingerprint (it is still a guess, and test_heavy_queue.py runs such commands
        # side by side expecting them to share the machine budget).
        if (held or opts["kind"] == "cargo" or (crate is not None and named))                 and not nested and not in_held:
            root = root or worktree_root(argv)
            if not held:
                rec["lock"] = {"h": worktree_hash(root), "root": root, "warm": bool(warm)}
            else:
                lock_hash = worktree_hash(root)
                lrec = dict(rec, worktree=root, start=time.strftime("%Y-%m-%dT%H:%M:%S%z"),
                            hold=held)
                if warm:
                    lrec["warm"] = True
                why = {}
                got, wait_lock, arrival = acquire_lock(directory, lock_hash, lrec, cap, why=why)
                if not got:
                    lock_hash = None
                    _log_timeout(directory, agent, prio, kind, weight, wait_lock, argv,
                                 waited_on=why.get("waited_on", "lock"))
                    return EXIT_QUEUE_TIMEOUT
        cand = None
        if pool and crate is not None and not nested and not held:
            # A hit can only be in the slot this worktree used last.
            try:
                cand = affinity_slot(directory, wt)
            except Exception:
                cand = None
        if crate is not None and not nested and not held and (cand is not None or not pool):
            # A first look without the lock: a hit takes it and looks again, a miss looks again
            # once admitted. Fail-open: no fingerprint, no hit. A pool run with no slot of its
            # own yet gets its fingerprint once it has leased one.
            try:
                tdir = resolve_target_dir(argv, crate, root, os.getcwd(),
                                          str(slot_dir(cand)) if cand is not None else None)
                fp = (crate, tdir, *fingerprint_pair(argv, crate, root, tdir))
                hit = registry_hit(directory, tdir, fp[2], root)
                if hit and lock_hash is None and not in_held:
                    # A hit runs at weight 0, but it still touches the worktree's target dir:
                    # it waits for the worktree lock like any other cargo run, then re-checks
                    # the registry, since the holder it waited for may have rebuilt it.
                    root = root or worktree_root(argv)
                    lock_hash = worktree_hash(root)
                    lrec = dict(rec, worktree=root, hold=False,
                                start=time.strftime("%Y-%m-%dT%H:%M:%S%z"))
                    lrec.pop("lock", None)  # take it now, not at admission
                    if warm:
                        lrec["warm"] = True
                    why = {}
                    got, wait_lock, arrival = acquire_lock(
                        directory, lock_hash, lrec, cap,
                        fail_on_hold=bool(opts["agent"]) and bool(rec.get("lock")), why=why)
                    if not got:
                        lock_hash = None
                        _log_timeout(directory, agent, prio, kind, weight, wait_lock, argv,
                                     waited_on=why.get("waited_on", "lock"))
                        return EXIT_QUEUE_TIMEOUT
                    hit = registry_hit(directory, tdir, fp[2], root)
            except BrokerDead:
                raise
            except Exception as exc:
                fp = None
                hit = False
                sys.stderr.write(f"heavy: no fingerprint: {exc}\n")
        if hit and pool:
            # A hit still leases its slot (exclusive), and only counts while the slot is
            # still this worktree's: if somebody else holds or took it, it is a miss.
            try:
                lease = try_lease_slot(directory, wt, only=cand)
                if (lease is None or not _same_wt(lease[2], wt)
                        or not registry_hit(directory, fp[1], fp[2], root)):
                    release_slot(directory, lease)
                    lease = None
                    hit = False
            except Exception:
                release_slot(directory, lease)
                lease = None
                hit = False
        if not hit and not held and lock_hash is not None:
            release_lock(directory, lock_hash)  # not a hit after all: queue without the lock
            lock_hash = None
        if hit:
            weight = 0
            # A weight-0 run never visits the queue, so it reaps dead entries itself.
            try:
                with Mutex(directory):
                    _entries(directory / "queue")
                    _entries(directory / "held")
            except Exception:
                pass
            env = dict(os.environ)
            env.pop("NUCLEOS_HEAVY_TOKEN", None)
        elif held:
            env = dict(os.environ)
            # A hold-worktree started under a token holder (`heavy.py -- bash gates.sh x`, where
            # gates.sh opens its own session) keeps the marker: its steps are the holder's work,
            # and queueing them for a token the holder already owns would wait on itself (seen
            # 2026-10-22: outer weight 3 + inner clippy 3 > capacity 4, never admitted).
            if not nested:
                env.pop("NUCLEOS_HEAVY_TOKEN", None)
            env["NUCLEOS_HEAVY_HELD"] = str(os.getpid())
            env["NUCLEOS_HEAVY_PRIO"] = str(prio)
        elif nested:
            # A call made under a broker that already holds a token takes no second one
            # (it would wait on its own parent). The token covers ONE nesting level: the
            # child below does not inherit it, so a chain that keeps re-entering the
            # broker is bounded by the wait cap instead of recursing for ever.
            env = dict(os.environ)
            env.pop("NUCLEOS_HEAVY_TOKEN", None)
        else:
            # Lock free, then token (admission takes both), then a slot. When every slot is
            # busy both are handed back while waiting (a slot waiter must not hold machine
            # budget a slot holder's nested call may need), then the request re-queues at its
            # original arrival.
            t_q = time.time()
            arrival_q = arrival or time.time_ns()
            poll = _env_float("NUCLEOS_HEAVY_POLL_S", 0.5)
            lock_waited = 0.0  # the part of the time since t_q spent waiting for the lock
            if not warm and not in_held:
                _fast_classify(directory, rec, kind, argv)
                while (twin := _dedup_enqueue(directory, rec, argv, arrival_q)) is not None:
                    code = _dedup_follow(directory, twin, t_q + cap)
                    if code is not None:
                        return code

            def _light_attempt() -> bool:
                # Only a plain command qualifies: one that takes the worktree lock or a
                # target-dir slot is cargo work, whatever its class says.
                nonlocal light
                if rec.get("lock") or lock_hash is not None or pool or crate is not None:
                    return False
                if try_light_lane(directory, rec, argv, verdict, kind, warm):
                    light = True
                return light

            while True:
                if rec.get("lock"):
                    why = {}
                    got, waited, _ = acquire_lock(
                        directory, rec["lock"]["h"], rec, max(0.0, cap - (time.time() - t_q)),
                        fail_on_hold=bool(opts["agent"]), why=why, arrival_ns=arrival_q)
                    wait_lock += waited
                    lock_waited += waited
                    if not got:
                        try:  # the entry written at enqueue, if it is still in queue/
                            _unlink(directory / "queue"
                                    / f"{_prio_tag(rec['prio'])}-{arrival_q}-{os.getpid()}")
                        except OSError:
                            pass
                        if why.get("waited_on") == "superseded":
                            code = _dedup_follow(directory, f"{arrival_q}-{os.getpid()}",
                                                 t_q + cap)
                            return EXIT_QUEUE_TIMEOUT if code is None else code
                        _log_timeout(directory, agent, prio, kind, weight, wait_lock, argv,
                                     waited_on=why.get("waited_on", "lock"))
                        return EXIT_QUEUE_TIMEOUT
                admitted, _ = acquire_token(directory, rec, max(0.0, cap - (time.time() - t_q)),
                                            arrival_q, light=_light_attempt)
                if rec.pop("bounced", False):
                    continue  # somebody took the lock first: wait for it again
                if not admitted:
                    if rec.get("superseded"):
                        code = _dedup_follow(directory, f"{arrival_q}-{os.getpid()}", t_q + cap)
                        return EXIT_QUEUE_TIMEOUT if code is None else code
                    _log_timeout(directory, agent, prio, kind, weight,
                                 wait_lock, argv, waited_on="token",
                                 wait_token=max(0.0, time.time() - t_q - lock_waited))
                    return EXIT_QUEUE_TIMEOUT
                if light:
                    break  # admitted by the light lane: no token to hold or hand back
                holding = True
                if rec.get("lock"):
                    lock_hash = rec["lock"]["h"]  # taken by the admission
                adm_snap = _admission_snapshot(directory, rec)
                if not pool:
                    break
                try:
                    lease = try_lease_slot(directory, wt, session=held_session())
                except Exception as exc:
                    pool = False  # fail-open: run without an injected dir
                    sys.stderr.write(f"heavy: target slot lease failed: {exc}\n")
                    break
                if lease is not None:
                    break
                if lock_hash is not None:
                    release_lock(directory, lock_hash)
                    lock_hash = None
                release_token(directory)
                holding = False
                t_sw = time.time()
                while not any_slot_free(directory, held_session()):
                    if time.time() - t_q >= cap:
                        sys.stderr.write(
                            f"heavy: waited {int(time.time() - t_q)}s for a free cargo target "
                            "slot; nothing was compiled - try again, re-run with the Bash tool "
                            "timeout set to 600000\n")
                        _log_timeout(directory, agent, prio, kind, weight,
                                     wait_lock, argv, waited_on="slot",
                                     wait_token=max(0.0, time.time() - t_q - lock_waited),
                                     wait_slot=wait_slot + time.time() - t_sw)
                        return EXIT_QUEUE_TIMEOUT
                    NOTICE.queued("heavy: queued, waiting for a free cargo target slot\n")
                    _lane_beat(directory, own=rec)
                    time.sleep(poll)
                wait_slot += time.time() - t_sw
            wait_token = max(0.0, time.time() - t_q - lock_waited)
            if rec.get("lock"):
                fp, cand = None, None  # looked at without the lock: computed again under it
            env = dict(os.environ)
            if light:
                # A light-lane run holds no token, so its child must not look like a token
                # holder's: a heavy.py call made inside it queues for a token like any other.
                env.pop("NUCLEOS_HEAVY_TOKEN", None)
            else:
                env["NUCLEOS_HEAVY_TOKEN"] = str(os.getpid())
        if pool and lease is None and nested:
            # No token to give back here (nested runs under its parent's token).
            t_s = time.time()
            try:
                lease = lease_slot_wait(directory, wt, cap, held_session())
            except BrokerDead:
                raise
            except Exception as exc:
                lease = None
                pool = False
                sys.stderr.write(f"heavy: target slot lease failed: {exc}\n")
            wait_slot += time.time() - t_s
            if pool and lease is None:
                _release_all(directory, lock_hash, holding)
                lock_hash = None
                holding = False
                _log_timeout(directory, agent, prio, kind, weight, wait_lock, argv,
                             waited_on="slot", wait_token=time.time() - t_s,
                             wait_slot=time.time() - t_s)
                return EXIT_QUEUE_TIMEOUT
        if lease is not None:
            try:
                prepare_slot(directory, lease, wt, cargo_argv[0] if cargo_argv else "cargo",
                             os.getcwd(), cargo_argv or argv)
                _ensure_disk_floor(directory, lease)
                inject = lease[1]
                if crate is not None and not nested and not held and (
                        fp is None or fp[1] != _real(inject)):
                    try:
                        tdir = resolve_target_dir(argv, crate, root, os.getcwd(), inject)
                        fp = (crate, tdir, *fingerprint_pair(argv, crate, root, tdir))
                    except Exception as exc:
                        fp = None
                        sys.stderr.write(f"heavy: no fingerprint: {exc}\n")
            except Exception as exc:
                sys.stderr.write(f"heavy: target slot setup failed: {exc}\n")
                release_slot(directory, lease)
                lease = None
                inject = None
        if fp is not None and cand is not None and lease is None:
            fp = None  # computed for a slot this run did not get: never record it
        if rec.get("lock") and holding and crate is not None:
            # Admitted, lock held: whoever held it before may have built exactly this.
            try:
                if fp is None and not pool:
                    tdir = resolve_target_dir(argv, crate, root, os.getcwd(), None)
                    fp = (crate, tdir, *fingerprint_pair(argv, crate, root, tdir))
                if (fp is not None and (lease is None or _same_wt(lease[2], wt))
                        and registry_hit(directory, fp[1], fp[2], root)):
                    release_token(directory)
                    holding, hit, weight = False, True, 0
                    env.pop("NUCLEOS_HEAVY_TOKEN", None)
            except Exception as exc:
                fp = None
                sys.stderr.write(f"heavy: no fingerprint: {exc}\n")
        run_argv = argv
        if tree and env is not None:
            _ensure_disk_floor(directory, None, tree_headroom_gb(tree))
            apply_tree_env(env, tree).pop("CARGO_TARGET_DIR")  # placed just below
            inject = tree
        if inject and env is not None:
            # A direct cargo call gets the slot as a flag (see `with_target_dir`); a wrapper's
            # inner cargo can only be reached through the env var.
            run_argv = with_target_dir(argv, inject) or argv
            if run_argv is argv:
                env["CARGO_TARGET_DIR"] = inject
        elif env is not None:
            moved = env_target_dir_flag(argv, env)
            if moved:
                run_argv = moved[0]
                for k in moved[1]:
                    stripped[k] = env.pop(k)
        if env is not None:
            pin_sccache_env(env)  # one server, one cache for every job (also a wrapper's cargo)
            if not tree:
                _ensure_sccache_server(argv, env)  # before the job below, so it outlives this run
        if env is not None and _is_cargo(argv):
            env.update(foreign_profile_env(env))  # #112: another user's profile in the cargo config
        if env is not None and not tree and (held or kind == "cargo" or cargo_argv):
            ensure_sccache_server(env)  # #802: before the child joins the kill-on-close job
            _ensure_sccache_wmi_fallback(env)  # #805: WMI fallback when the job forbids breakaway
        ff = _failfirst_plan(argv, run_argv, directory)
        run_argv = ff.run_argv
        facts = _test_facts(argv)
        row_tap = _join_taps(ff.tap, cplan.tap)
        eff_td = None
        if kind in ("cargo", "auto") and _is_cargo(argv):
            eff_td = (inject or os.environ.get("CARGO_TARGET_DIR")
                      or os.environ.get("CARGO_BUILD_TARGET_DIR")
                      or next(iter(_flag_values(_cargo_args(argv), "--target-dir")[-1:]), None))
            if fp is not None:
                eff_td = fp[1]
        job = make_kill_on_close_job()
        row = {
            "v": LOG_VERSION, "ts": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
            "worktree": os.getcwd(), "agent": agent,
            "prio": prio, "eff_prio": prio, "kind": kind, "weight": weight,
            "wait_lock_s": round(wait_lock, 3), **_wait_split(wait_token, wait_slot),
            "token": bool(holding), "nested": nested, "in_held": in_held,
        }
        if rec.get("adm"):
            row["adm"] = rec["adm"]
        if warm:
            row["warm"] = True
        if light:
            row["lane"] = "light"
        elif rec.get("lane"):
            row["lane"] = rec["lane"]
        if session:
            row["session"] = session
        if eff_td:
            row["target_dir"] = _norm_td(eff_td)
    except BrokerDead as exc:
        _release_all(directory, lock_hash, holding, lease)
        _drop_queued_entries(directory)  # a stale own entry would be a "twin" for the next request
        return _broker_dead(exc)
    except MutexBusy as exc:
        # Contention on the broker's own mutex is not a broker bug: running the command here
        # would put it outside the budget exactly when the machine is loaded (2026-10-22).
        if lease is not None and env is not None:
            env.pop("CARGO_TARGET_DIR", None)
        _release_all(directory, lock_hash, holding, lease)
        _drop_queued_entries(directory)
        waited = time.time() - t_start
        if wait_max_s(opts["wait-max"], opts["agent"]) == float("inf"):
            # No deadline to report: a mutex busy past its own wait, outside the queue loops
            # that retry it, is a broker that stopped answering.
            return _broker_dead(exc)
        sys.stderr.write(
            f"heavy: broker mutex busy for {int(waited)}s ({exc}); nothing was compiled - "
            "try again, re-run with the Bash tool timeout set to 600000\n")
        try:
            _log_timeout(directory or _safe_state_dir(), opts["agent"], None, opts["kind"],
                         None, waited, argv, waited_on="mutex")
        except Exception:
            pass
        return EXIT_QUEUE_TIMEOUT
    except Exception as exc:
        if lease is not None and env is not None:
            env.pop("CARGO_TARGET_DIR", None)  # the lease goes now: build without it
        if env is not None:
            env.update(stripped)  # the fallback re-runs the original argv: give back the dirs
        if tree:  # a broker bug must not put a tree's gate back on the pool's settings
            env = apply_tree_env(dict(os.environ) if env is None else env, tree)
        had_token = bool(holding)  # _release_all hands it back; the row says what it WAS
        _release_all(directory, lock_hash, holding, lease)
        _drop_queued_entries(directory)  # the one written at enqueue must not block the queue
        stop = mark_started(held)
        if stop is not None:
            return stop
        tail = OutputTail()
        if _LANE_REQ:
            _LANE_REQ["t_start"] = int(time.time() * 1000)
        try:
            code, stats = run_child(argv, env, None, tap=tail.feed)
        except OSError as exc2:
            code, stats = _spawn_failed(argv, exc2), _new_stats()
            tail = None
        fallback_row = {
            "v": LOG_VERSION, "ts": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
            "token": had_token, "nested": nested, "in_held": in_held,
            "end": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
            "worktree": os.getcwd(), "agent": opts["agent"], "prio": None, "eff_prio": None,
            "kind": opts["kind"], "weight": None, "wait_lock_s": 0.0, "wait_token_s": 0.0,
            "run_s": round(time.time() - t_start, 3), "compiled": stats["compiled"],
            "fp_hit": False, "fp_miss": False, "exit": code,
            "argv0": argv[0], "argv": _log_argv(argv), "broker_error": f"{type(exc).__name__}: {exc}",
        }
        _tail_save(tail, _safe_state_dir(), fallback_row)
        append_log(fallback_row, _safe_state_dir())
        return code

    NOTICE.admitted()
    stop = mark_started(held)  # admitted: the unit's warm dir is in use from here on
    if stop is not None:
        _release_all(directory, lock_hash, holding, lease)
        return stop
    t_run = time.time()
    if _LANE_REQ:
        _LANE_REQ["t_start"] = int(t_run * 1000)
    drop_at: list[float] = []
    try:
        yield_check = None
        if warm and holding and not nested and not held:
            yield_check = lambda: _warm_should_yield(directory, lock_hash)  # noqa: E731
        on_test_phase = None
        if (holding and weight > 1 and _is_cargo(argv)
                and not (nested or held or light or warm)
                and os.environ.get("NUCLEOS_HEAVY_PHASE_DROP") != "0"):
            def on_test_phase() -> None:
                # The compile is over: the held weight falls to 1 while the tests run.
                if drop_token_weight(directory, ctime):
                    drop_at.append(time.time() - t_run)
        own_held = holding and not (nested or held or light)
        held_extra = None
        if own_held:
            cargo_held = sum(1 for _f, r in _entries(directory / "held", reap=False)
                             if _is_cargo(r.get("argv") or []))
            cj = apply_cargo_jobs(env, run_argv, rec.get("pred_cores"), cargo_held=cargo_held)
            if cj is not None:
                held_extra = {"cargo_jobs": cj}
                row["cargo_jobs"] = cj
            try:
                hc_t = _cost_mod()
                if hc_t is not None and hc_t.is_suite_class(rec.get("cls")):
                    n_suites = hc_t.held_suites(_entries(directory / "held", reap=False))
                    share = apply_test_threads(env, rec.get("cls"), hc_t.logical_of(None),
                                               n_suites)
                    if share is not None:
                        row["cpu_share"] = share
            except Exception:
                pass  # fail-open: no share, the child runs as before
        if env is not None and not tree and (_is_cargo(argv) or kind == "cargo"):
            ensure_sccache_server(env)  # before the child, so it is not born inside `job`
        sc_before = (sccache_counters(env)
                     if env is not None and not tree and _is_cargo(argv) else None)
        tail = OutputTail()
        code, stats = _run_brokered(argv, run_argv, env, job, row, low=warm,
                                    progress=directory / "progress" / str(os.getpid()),
                                    yield_check=yield_check, on_test_phase=on_test_phase,
                                    tap=_join_taps(row_tap, tail.feed), facts=facts,
                                    held_dir=directory if own_held else None,
                                    held_extra=held_extra)
    except OSError as exc:
        code, stats = _spawn_failed(argv, exc), _new_stats()
        row["broker_error"] = f"spawn: {exc}"
        tail = None  # the command never ran: there is no output to keep
    except BaseException:
        _release_all(directory, lock_hash, holding, lease)
        raise
    if sc_before is not None:
        row.update(sccache_delta(sc_before, sccache_counters(env)))
    stalled = bool(stats.get("stalled"))
    pressure = bool(stats.get("pressure")) and not stalled
    preempted = bool(stats.get("preempted")) and not stalled
    if pressure:
        code = EXIT_QUEUE_TIMEOUT
        row["reason"] = "pressure"
        preempted = False
    if preempted:
        code = EXIT_QUEUE_TIMEOUT  # a stopped warm: its exit is ours, not the killed tree's
    row.update({
        "run_s": round(time.time() - t_run, 3), "compiled": stats["compiled"],
        **{k: stats[k] for k in ("cpu_s", "prep_cpu_s") if k in stats},
        "fp_hit": hit, "fp_miss": hit and stats["compiled"], "exit": code,
        "argv0": argv[0], "argv": _log_argv(argv),
        "end": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
    })
    ff.finish(code, bool(stats.get("compile_error")),
              stalled or preempted or pressure or code == EXIT_SPAWN_FAILED)
    cplan.finish(code, narrowed=bool(getattr(ff, "narrowed", False)),
                 interrupted=stalled or preempted or pressure or code == EXIT_SPAWN_FAILED,
                 run_s=row["run_s"])
    row.update(cplan.log_fields())
    _log_test_facts(row, facts, stalled or preempted or pressure)
    if drop_at:
        row["weight_drop_s"] = round(drop_at[0], 3)
    if preempted:
        row["preempted"] = True
    if stats.get("suspended_s"):
        row["suspended_s"] = stats["suspended_s"]
    try:
        hc = _cost_mod()
        row.update(hc.measure_fields(stats, row["run_s"], job))
        row["cls"] = hc.class_key(
            argv, bool(verdict and verdict.filtered), bool(stats.get("compiled")))
        row["pred_cores"] = rec.get("pred_cores")
        row["pred_mem_mb"] = rec.get("pred_mem_mb")
        alt = rec.get("pred_alt")
        if isinstance(alt, list) and len(alt) == 3 and alt[0] == row["cls"]:
            row["pred_cores"], row["pred_mem_mb"] = alt[1], alt[2]
    except Exception:
        pass
    if stalled:
        row["stalled"] = True
        # Ten idle minutes say nothing about what the command costs: with no class, the row stays
        # out of costs.json and light.json, as an exit 75 does.
        row.pop("cls", None)
    # Register and log BEFORE releasing: the lock's next owner reads the registry the moment
    # it holds the lock, and must see what this run just built.
    try:
        if fp is not None:
            _record_fingerprint(directory, fp, root, code, stats)
    except Exception as exc:  # a full disk must never change the job's exit code
        sys.stderr.write(f"heavy: could not record the fingerprint: {exc}\n")
    _tail_save(tail, directory, row)
    if holding and adm_snap is not None and not (nested or held or light):
        try:  # the per-job metric line (spec 2026-12-06 3.5); observation only
            _logs_mod().complete_metric(row, {
                **adm_snap, "slot": lease[0] if lease else None,
                "affinity_hit": _lease_affinity_hit(lease, wt) if pool else None})
        except Exception:
            pass
    append_log(row, directory)
    _anomaly_trigger(directory, row)
    if rec.get("dedup_key") and not (stalled or preempted or pressure):
        _dedup_publish(directory, rec, arrival_q, code)
    _release_all(directory, lock_hash, holding, lease)
    try:
        _cost_mod().rebuild_costs(directory)
    except Exception:
        pass
    try:
        _cost_mod().rebuild_light(directory)
    except Exception:
        pass
    return _PREEMPTED if preempted else code


_SRC_STATE: str | None = None  # source-state id of this run (heavy_cache); stamped on its log rows


def _cache_plan(argv: list[str], held: bool):
    """Result cache (scripts/heavy_cache.py): looks the command up by source state BEFORE the
    queue, the token and the worktree lock. Fail-open: an inert plan on any problem."""
    global _SRC_STATE
    try:
        sys.path.insert(0, str(Path(__file__).resolve().parent))
        import heavy_cache  # type: ignore

        if held or os.environ.get("NUCLEOS_HEAVY") == "0":
            return heavy_cache.Plan(None, os.getcwd(), argv, sys.stderr, sys.stdout)
        plan = heavy_cache.prepare(argv, state_dir(), os.getcwd())
        _SRC_STATE = plan.state
        return plan
    except Exception:
        return _InertCache()


class _InertCache:
    hit = None
    tap = None
    state = None

    def finish(self, *_a, **_k) -> None:
        pass

    def log_fields(self) -> dict:
        return {}


def _sccache_retry_mod():
    """scripts/heavy_tests/heavy_sccache_retry.py, or None: without it a run is untouched
    (fail-open). It sits in that directory because the tests map claims all of it for `broker`."""
    try:
        sys.path.insert(0, str(Path(__file__).resolve().parent))
        from heavy_tests import heavy_sccache_retry  # type: ignore

        return heavy_sccache_retry
    except Exception:
        return None


def _ensure_sccache_server(argv: list[str], env: dict) -> None:
    mod = _sccache_retry_mod()
    if mod is not None and (_is_cargo(argv) or any(a.endswith("gates.sh") for a in argv)):
        mod.ensure_server(_sccache_exe(env), env)


def _run_brokered(argv: list[str], run_argv: list[str], env: dict | None, job, row: dict,
                  **kw) -> tuple[int, dict]:
    """run_child; a cargo run that lost the sccache server runs once more without it (#799). A
    wrapper is never repeated whole: its inner cargo calls come through the broker themselves."""
    mod = _sccache_retry_mod() if _is_cargo(argv) else None
    if mod is None:
        return run_child(run_argv, env, job, **kw)
    return mod.run(run_child, run_argv, env, job, row, **kw)


def _join_taps(*taps):
    taps = [t for t in taps if t is not None]
    if len(taps) < 2:
        return taps[0] if taps else None

    def both(seg: bytes) -> None:
        for t in taps:
            t(seg)
    return both


# The end of each job's output, kept in `<state dir>/tails/` where it can be read after the job
# is gone; the job's log.jsonl row names the file.
TAIL_DIR_NAME = "tails"
TAIL_MAX_LINES = 200
TAIL_MAX_BYTES = 64 * 1024
TAIL_KEEP_FILES = 200
TAIL_KEEP_S = 7 * 86400.0


class OutputTail:
    """The last TAIL_MAX_LINES output segments, never more than TAIL_MAX_BYTES of them."""

    def __init__(self) -> None:
        self._lines: collections.deque[bytes] = collections.deque()
        self._size = 0
        self._lock = threading.Lock()  # stdout and stderr are pumped by two threads

    def feed(self, seg: bytes) -> None:
        """One segment of either stream, terminator included. A segment ending in a lone `\\r`
        is a progress bar redraw, about to be overwritten: keeping them would push the real
        lines out."""
        if seg.endswith(b"\r"):
            return
        seg = seg[-TAIL_MAX_BYTES:]  # one huge line keeps only its end
        with self._lock:
            self._lines.append(seg)
            self._size += len(seg)
            while len(self._lines) > TAIL_MAX_LINES or self._size > TAIL_MAX_BYTES:
                self._size -= len(self._lines.popleft())

    def data(self) -> bytes:
        with self._lock:
            return b"".join(self._lines)

    def save(self, directory) -> str | None:
        """Write the tail to a new file under `directory`/tails and prune the older ones.
        Returns the file's path, or None when it could not be written."""
        tails = Path(directory).absolute() / TAIL_DIR_NAME
        # The pid tells concurrent jobs apart; the random part, a reused pid within a second.
        name = f"{time.strftime('%Y%m%d-%H%M%S')}-{os.getpid()}-{os.urandom(4).hex()}.log"
        path = tails / name
        try:
            tails.mkdir(parents=True, exist_ok=True)
            with open(path, "xb") as f:
                f.write(self.data())
        except OSError:
            return None
        _prune_tails(tails, keep=path)
        return str(path)


def _prune_tails(tails: Path, keep: Path) -> None:
    """Remove tail files older than TAIL_KEEP_S, then the oldest beyond TAIL_KEEP_FILES. `keep`
    (the file just written) counts towards the limit and is never removed."""
    found: list[tuple[float, Path]] = []
    try:
        for f in tails.glob("*.log"):
            if f.name == keep.name:
                continue
            try:
                found.append((f.stat().st_mtime, f))
            except OSError:
                pass  # another broker pruned it first
    except OSError:
        return
    found.sort(reverse=True)  # newest first
    now = time.time()
    for i, (mtime, f) in enumerate(found):
        if i >= TAIL_KEEP_FILES - 1 or now - mtime > TAIL_KEEP_S:
            try:
                f.unlink()
            except OSError:
                pass  # already gone, or open in a reader


def _tail_save(tail: OutputTail | None, directory: Path, row: dict) -> None:
    """Write the tail and note its path in the job's log row; never changes the job's outcome."""
    if tail is None:
        return
    try:
        path = tail.save(directory)
        if path:
            row["output_tail"] = path
    except Exception:
        pass


def _cache_hit(plan, argv: list[str], opts: dict) -> int:
    plan.replay()
    now = time.strftime("%Y-%m-%dT%H:%M:%S%z")
    append_log({
        "v": LOG_VERSION, "ts": now, "end": now, "worktree": os.getcwd(),
        "agent": opts["agent"] or os.environ.get("NUCLEOS_HEAVY_AGENT"), "prio": None,
        "eff_prio": None, "kind": opts["kind"], "weight": 0, "wait_lock_s": 0.0,
        "wait_token_s": 0.0, "token": False, "nested": False, "in_held": False,
        "run_s": 0.0, "compiled": False, "fp_hit": False, "fp_miss": False, "exit": 0,
        "argv0": argv[0], "argv": _log_argv(argv), "cache_hit": True,
        "cache_ts": plan.hit.get("ts"), "src_state": plan.state, **plan.log_fields(),
    }, plan.directory)
    return 0


class _NoFailFirst:
    """Stand-in when heavy_failfirst cannot be loaded: the run is untouched."""
    tap = None

    def __init__(self, run_argv: list[str]) -> None:
        self.run_argv = run_argv

    def finish(self, *_a, **_k) -> None:
        pass


def _failfirst_plan(argv: list[str], run_argv: list[str], directory: Path):
    """Failed-first re-runs (scripts/heavy_failfirst.py): a test command that failed before in
    this worktree runs only its failed tests, and says so on stderr. Fail-open."""
    try:
        sys.path.insert(0, str(Path(__file__).resolve().parent))
        import heavy_failfirst  # type: ignore

        return heavy_failfirst.prepare(argv, run_argv, directory, os.getcwd())
    except Exception:
        return _NoFailFirst(run_argv)


def _test_facts(argv: list[str]):
    """A _TestFacts for a brokered test command (cargo test / nextest, go test, vitest), else
    None. Fail-open: no facts, the run is untouched."""
    try:
        sys.path.insert(0, str(Path(__file__).resolve().parent))
        import heavy_failfirst  # type: ignore

        runner = heavy_failfirst.detect(argv)
        if runner is None:
            return None
        return _TestFacts(runner, heavy_failfirst.line_event)
    except Exception:
        return None


def _final_gate_tree() -> bool:
    try:
        import heavy_cache  # type: ignore

        return bool(heavy_cache.final_gate_tree(os.getcwd()))
    except Exception:
        return False


def _log_test_facts(row: dict, facts, interrupted: bool) -> None:
    """Add the test-run facts to the log row, and say on stderr which nextest tests only passed on
    a retry: a flaky test is never silently green. Additive: old readers ignore the keys."""
    if facts is None:
        return
    try:
        row.update(facts.fields(row["run_s"]))
        env = os.environ
        row["full"] = (env.get("NUCLEOS_HEAVY_FULL") == "1" if "NUCLEOS_HEAVY_FULL" in env
                       else _final_gate_tree())
        names = facts.flaky_names()
        if names and not interrupted:
            row["tests_flaky_names"] = names[:8]  # the names the dev-anomalies detector counts
            shown = ", ".join(names[:8]) + (f" and {len(names) - 8} more" if len(names) > 8 else "")
            sys.stderr.write(
                f"heavy: FLAKY: {len(names)} test(s) failed an attempt and passed on retry "
                f"(not counted as failures; logged as tests_flaky): {shown}\n")
            sys.stderr.flush()
    except Exception:
        pass


def _record_fingerprint(directory: Path, fp, root: str, code: int, stats: dict) -> None:
    """Register the fingerprint after a run that left a usable target dir: exit 0, or a
    test-only failure. Any other failure may have half-rewritten it, so the entry goes."""
    try:
        _, tdir, fingerprint, state = fp
        test_only = stats["test_failed"] and not stats["compile_error"]
        if code == 0 or test_only:
            registry_write(directory, tdir, fingerprint, root, state)
        else:
            registry_forget(directory, tdir)
    except Exception as exc:
        sys.stderr.write(f"heavy: could not record the fingerprint: {exc}\n")


def _log_timeout(directory, agent, prio, kind, weight, waited, argv, *,
                 waited_on: str = "lock", wait_token: float = 0.0,
                 wait_slot: float = 0.0) -> None:
    """A run that gave up waiting still leaves a row, so `report` counts the exit 75.

    `waited` is the lock wait (`wait_lock_s`); `wait_token` is the token/slot wait
    (`wait_token_s`). `waited_on` names the refusal: lock | gate | estimate | token | slot | mutex."""
    append_log({
        "v": LOG_VERSION, "ts": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        "worktree": os.getcwd(), "agent": agent, "prio": prio, "eff_prio": prio,
        "kind": kind, "weight": weight, "wait_lock_s": round(waited, 3),
        **_wait_split(wait_token, wait_slot),
        "run_s": 0.0, "compiled": False, "fp_hit": False, "fp_miss": False,
        "exit": EXIT_QUEUE_TIMEOUT, "waited_on": waited_on, "argv0": argv[0], "argv": _log_argv(argv),
    }, directory)


def _release_all(directory, lock_hash, holding: bool, lease=None) -> None:
    """Free the target slot, hand the worktree lock on, keep the token until its new owner
    is queued, then drop the token. Never raises: release must not turn a finished run into
    a failure. The slot goes first so the lock's next owner can take it back by affinity."""
    release_light(directory)
    release_slot(directory, lease)
    try:
        succ = release_lock(directory, lock_hash) if lock_hash else None
        if holding:
            await_successor(directory, succ)
    except Exception as exc:
        sys.stderr.write(f"heavy: could not release the worktree lock: {exc}\n")
    finally:
        if holding:
            release_token(directory)


def _safe_state_dir() -> Path:
    try:
        return state_dir()
    except Exception:
        return Path(".")


# ------------------------------------------------------------------ other subcommands


def _read_log(since: str | None) -> list[dict]:
    rows = []
    path = state_dir() / "log.jsonl"
    if not path.exists():
        return rows
    for line in path.read_text(encoding="utf-8").splitlines():
        try:
            row = json.loads(line)
        except ValueError:
            continue
        if since and str(row.get("ts", ""))[:10] < since:
            continue
        rows.append(row)
    return rows


def _age(rec_path: Path, rec: dict | None = None) -> str:
    try:
        if rec and isinstance(rec.get("acquired"), (int, float)):
            return f"{max(0, int(time.time() - rec['acquired']))}s"
        return f"{int(time.time() - rec_path.stat().st_mtime)}s"
    except OSError:
        return "?"


def _line(rec: dict, extra: str) -> str:
    argv = " ".join(str(a) for a in (rec.get("argv") or []))
    return (f"  {extra} pid={rec.get('pid')} weight={rec.get('weight')} "
            f"agent={rec.get('agent')} worktree={rec.get('worktree')} argv={argv}")


def status_snapshot() -> dict:
    """The broker state as plain data (`status --json`; shape fixed by the tree plan §3.4)."""
    d = state_dir()
    order = _queue_order(_entries(d / "queue", reap=False), d)
    held = _entries(d / "held", reap=False)
    try:
        total = target_slots()
        free = sum(1 for k in range(1, total + 1) if not _slot_busy(_read_slot(d, k)))
        slots = {"total": total, "free": free}
    except Exception:
        slots = {"total": 0, "free": 0}
    wt = d / "wt"
    locks = []
    for lock in (sorted(wt.glob("*.lock")) if wt.is_dir() else []):
        try:
            rec = json.loads(lock.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            continue
        if not isinstance(rec, dict):
            continue
        locks.append({
            "hash": lock.name[: -len(".lock")],
            "worktree": str(rec.get("worktree") or "").replace("\\", "/"),
            "pid": rec.get("pid"),
            "alive": bool(is_alive(rec.get("pid"), rec.get("ctime"))),
            "acquired": rec.get("acquired"),
        })
    return {
        "capacity": capacity(),
        "held_weight": sum(int(r.get("weight") or 1) for _, r in held),
        "queue": len(order),
        "slots": slots,
        "locks": locks,
    }


def cmd_status_json() -> int:
    print(json.dumps(status_snapshot()))
    return 0


def _auto_status_lines(d: Path) -> list[str]:
    """One line per auto number: effective value, mode, H, f, last change and reason. Reads the
    snapshot only (status never samples). Never raises."""
    out: list[str] = []
    try:
        hc = _cost_mod()
        fx = hc.auto_fixed_values()
        fx["cap_max"] = cap_max_fixed()
        eff = {"suite_cap": hc.suite_cap(), "max_jobs": hc.dynamic_max_jobs(),
               "target_slots": target_slots(), "cap_max": cap_max()}
        for n in ("suite_cap", "max_jobs", "target_slots", "cap_max"):
            if n == "cap_max":
                m = hc.auto_mode(n)
                info = {"mode": m, "H": None, "f": None, "last_change": None,
                        "reason": "suite_cap - 1" if m == "auto" else "fixed mode"}
            else:
                _v, info = hc.auto_effective(n, fx[n], d)
            lc = info.get("last_change")
            when = f"{max(0, int(time.time() - lc))}s ago" if isinstance(lc, (int, float)) else "never"
            f = info.get("f")
            out.append(f"auto {n}: {eff[n]}  mode={info['mode']} fixed={fx[n]} H={info.get('H', '-')} "
                       f"f={'-' if f is None else f} last change {when}  reason: {info['reason']}")
    except Exception as exc:
        out.append(f"auto: unreadable ({exc})")
    return out


def cmd_lanes_probe() -> int:
    """`--lanes-probe`: rewrite the lane files once (the daemon runs it when they are stale).
    Always exit 0."""
    try:
        _lane_beat(state_dir(), force=True)
    except Exception:
        pass
    return 0


def cmd_probe() -> int:
    """One-shot: sample the machine, write headroom.json, print it. Fail-open: always exit 0, a
    failed sample writes nothing (the old snapshot goes stale and every number is fixed)."""
    try:
        hc = _cost_mod()
        p = hc.dynamic_probe()
        dk = _disk_sample(hc, state_dir(), force=True)
        snap = _auto_snapshot(hc, state_dir(), p, dk, force=True) if p else None
        print(json.dumps(snap) if snap else "heavy: probe unavailable, auto limits stay fixed")
    except Exception as exc:
        print(f"heavy: probe failed ({exc}), auto limits stay fixed")
    return 0


def cmd_status() -> int:
    d = state_dir()
    print(f"state: {d}  capacity: {capacity()}")
    order = _queue_order(_entries(d / "queue", reap=False), d)
    print(f"queue: {len(order)}")
    for pos, (f, rec) in enumerate(order, 1):
        # `wait_why` is what the waiter last wrote about its own refusal; a waiter behind the
        # head may never have evaluated one.
        why = ",".join(str(w) for w in rec.get("wait_why") or []) or (
            "behind_head" if pos > 1 else "capacity")
        reserve = _reserve_count(rec.get("reserve"))
        gate = f" project={rec.get('project')} reserve={reserve}" if reserve else ""
        print(_line(rec, f"{_prio_label(_int_prio(rec.get('prio')))} pos={pos} why={why} "
                         f"age={_age(f)}{gate}"))
    held = _entries(d / "held", reap=False)
    print(f"held: {len(held)}  weight: {sum(int(r.get('weight') or 1) for _, r in held)}")
    for f, rec in held:
        print(_line(rec, f"age={_age(f)}"))
    mod = _sibling_mod("heavy_lane_state")
    if mod is not None:
        try:
            print("\n".join(mod.status_lines(d)))
            admit = _sibling_mod("heavy_lane_admit")
            if admit is not None:
                print(admit.status_line(d))
        except Exception as exc:
            print(f"lanes: unreadable ({exc})")
    try:
        # Read the cached sample only; status never samples the disk itself.
        hc = _cost_mod()
        thr = hc.disk_threshold()
        gate = "gating on" if thr > 0 else "gating off"
        try:
            dk = json.loads((d / "disk.json").read_text(encoding="utf-8"))
        except (OSError, ValueError):
            dk = None
        if isinstance(dk, dict) and isinstance(dk.get("busy_pct"), (int, float)):
            q = dk.get("queue")
            qtxt = f" queue {q}" if isinstance(q, (int, float)) else ""
            ts = dk.get("ts")
            ago = (f" (sample {max(0, int(time.time() - ts))}s ago)"
                   if isinstance(ts, (int, float)) else "")
            print(f"disk: busy {dk['busy_pct']:.0f}%{qtxt}{ago}  threshold {thr:.0f}% ({gate})")
        elif thr > 0:
            print(f"disk: no sample  threshold {thr:.0f}%")
        else:
            print(f"disk: no sample  threshold 0% ({gate})")
    except Exception as exc:
        print(f"disk: unreadable ({exc})")
    try:
        hc = _cost_mod()
        cap_n, cap_src = hc.suite_cap_source(hc.dynamic_probe())

        def _int_env(name: str, lo: int) -> bool:
            try:
                return int(os.environ.get(name, "")) >= lo
            except ValueError:
                return False

        state = f"cap {cap_n}: {cap_src}" if cap_n > 0 else f"off, {cap_src}"
        n_suites = hc.held_suites(held)
        print(f"suites: {n_suites} held  ({state})")
        if hc.config_max_jobs(d) is not None:
            ceil_src = "file"
        elif _int_env("NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS", 1):
            ceil_src = "env"
        else:
            ceil_src = "derived"
        print(f"ceiling: {hc.dynamic_max_jobs()} ({ceil_src})")
        print(f"settle: {hc.settle_window(None, None):g}s")
        if os.environ.get("NUCLEOS_HEAVY_CPU_SHARE") == "0":
            print("cpu share: off")
        else:
            print(f"cpu share: {hc.cpu_share(hc.logical_of(None), max(1, n_suites))}")
    except Exception as exc:
        print(f"suites: unreadable ({exc})")
    for line in _auto_status_lines(d):
        print(line)
    light_runs = _entries(d / "light", reap=False)
    print(f"light: {len(light_runs)}")
    for f, rec in light_runs:
        print(f"  pid={rec.get('pid')} cls={rec.get('cls')} age={_age(f)}")
    wt = d / "wt"
    reaped = reap_dead_locks(d) if wt.is_dir() else []
    locks = sorted(wt.glob("*.lock")) if wt.is_dir() else []
    lock_lines: list[str] = []
    dead = 0
    for lock in locks:
        try:
            rec = json.loads(lock.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            continue
        alive = is_alive(rec.get("pid"), rec.get("ctime"))
        if not alive:
            dead += 1
        wdir = wt / (lock.name[: -len(".lock")] + ".waiters")
        waiting = sorted(_entries(wdir, reap=False), key=lambda it: _wkey(it[0]))
        lock_lines.append(_line(rec, f"lock={lock.name[: -len('.lock')]} age={_age(lock, rec)} "
                                     f"waiters={len(waiting)} state={'live' if alive else 'dead'}"))
        for pos, (f, wrec) in enumerate(waiting, 1):
            lock_lines.append(_line(wrec, f"  waiting {_prio_label(_wkey(f)[0])} pos={pos} "
                                          f"why=worktree_lock age={_age(f)}"))
    print(f"worktree locks: {len(locks)} (dead: {dead})")
    if reaped:
        print(f"reaped dead locks: {len(reaped)} ({', '.join(reaped)})")
    for text in lock_lines:
        print(text)
    try:
        stale_tmp = sum(len(_old_files(p, "*.tmp", TMP_STALE_S))
                        for p in (d, d / "target-slots"))
        stale_rec = sum(len(_old_files(d / sub, "*.json", RECORD_RETENTION_S))
                        for sub in ("failfirst", "td"))
        print(f"stale: {stale_tmp} tmp, {stale_rec} records")
    except Exception as exc:
        print(f"stale: unreadable ({exc})")
    try:
        n = target_slots()
        print(f"target slots: {n} (source: {target_slots_source()})  root: {_td_root()}")
        for k in range(1, n + 1):
            rec = _read_slot(d, k)
            who = (f"pid={rec.get('pid')} worktree={rec.get('worktree')}" if _slot_busy(rec)
                   else "free")
            if _session_alive(rec):
                who += f" pinned-by-session={rec.get('session')}"
            print(f"  slot {k}: {who} last={rec.get('last_worktree') or '-'}")
    except Exception as exc:
        print(f"target slots: unreadable ({exc})")
    return 0


def cmd_idle() -> int:
    """Exit 0 when nothing but the caller's own session (and idle-priority warms) uses the
    broker: no queued or held run, no other worktree lock, no slot another session holds.
    select_tests asks this before running its groups in parallel; any doubt answers busy."""
    d = state_dir()
    me = held_session()
    busy = []
    for kind in ("queue", "held"):
        for _, rec in _entries(d / kind, reap=False):
            if _int_prio(rec.get("prio")) < WARM_PRIO:
                busy.append(f"{kind}: pid={rec.get('pid')} {rec.get('worktree') or ''}".rstrip())
    wt = d / "wt"
    for lock in (sorted(wt.glob("*.lock")) if wt.is_dir() else []):
        rec = _read_lock(lock)
        if rec and rec.get("pid") != me:
            busy.append(f"lock: pid={rec.get('pid')} {rec.get('worktree') or ''}".rstrip())
    for k in range(1, target_slots() + 1):
        if _slot_busy(_read_slot(d, k), me):
            busy.append(f"slot {k}")
    for line in busy:
        print(line)
    print("idle" if not busy else f"busy ({len(busy)})")
    return 0 if not busy else 1


def cmd_gc() -> int:
    """Collect dead broker state now (the throttled sweep runs the same code)."""
    d = state_dir()
    try:
        counts = sweep(d)
    except TimeoutError:
        try:
            owner = json.loads((d / ".mutex" / "owner").read_text())
            who = f"pid {owner.get('pid')}"
        except (OSError, ValueError, AttributeError):
            who = "another broker call"
        sys.stderr.write(f"heavy gc: the broker mutex is busy (held by {who}); nothing was "
                         "removed - try again\n")
        return EXIT_QUEUE_TIMEOUT
    try:
        (d / SWEEP_STAMP).touch()
    except OSError:
        pass
    print(f"removed: locks={counts['locks']} waiters={counts['waiters']} "
          f"progress={counts['progress']}")
    return 0


def _warm_marker(directory: Path, root: str) -> Path:
    return directory / "warm" / (worktree_hash(root) + ".json")


def _warm_running(marker: Path) -> bool:
    try:
        rec = json.loads(marker.read_text(encoding="utf-8"))
        return is_alive(rec["pid"], rec.get("ctime"))
    except (OSError, ValueError, KeyError, TypeError):
        return False


def _is_warm(argv: list[str], root: str, cwd: str, directory: Path) -> bool:
    """The registry already holds this worktree at exactly the fingerprint a run of argv
    would have. Fail-open: any doubt means not warm."""
    try:
        found = resolve_crate_how(argv, root, cwd)
        if not found:
            return False
        crate = found[0]
        inject = None
        if injected_target_dir(argv, root, cwd) is not None:
            # A pool run is warm only in the slot it would get back by affinity.
            k = affinity_slot(directory, root)
            if k is None:
                return False
            inject = str(slot_dir(k))
        tdir = resolve_target_dir(argv, crate, root, cwd, inject)
        return registry_hit(directory, tdir, compute_fingerprint(argv, crate, root, tdir), root)
    except Exception:
        return False


def cmd_warm(args: list[str]) -> int:
    """Pre-build a worktree at idle priority: a detached broker queued at prio 3."""
    cwd, argv, i = os.getcwd(), [], 0
    while i < len(args):
        a = args[i]
        if a == "--":
            argv = args[i + 1:]
            break
        name, eq, val = a.partition("=")
        if name == "--cwd":
            if eq:
                cwd, i = val, i + 1
            elif i + 1 < len(args):
                cwd, i = args[i + 1], i + 2
            else:
                i += 1
            continue
        i += 1
    argv = argv or list(WARM_ARGV)
    if os.environ.get("NUCLEOS_HEAVY") == "0":
        print("heavy: broker off, nothing warmed")
        return 0
    try:
        os.chdir(cwd)
    except OSError as exc:
        sys.stderr.write(f"heavy: warm: {cwd}: {exc}\n")
        return 2
    cwd = os.getcwd()
    root = worktree_root()
    directory = state_dir()
    directory.mkdir(parents=True, exist_ok=True)
    marker = _warm_marker(directory, root)
    with Mutex(directory):
        if _warm_running(marker):
            print(f"heavy: already warming {root}")
            return 0
        if _is_warm(argv, root, cwd, directory):
            print(f"heavy: already warm {root}")
            return 0
        env = dict(os.environ, NUCLEOS_HEAVY_WARM="1")
        cmd = [sys.executable, str(Path(__file__).resolve()), "--prio", str(WARM_PRIO),
               "--kind", "cargo", "--agent", "warm", "--wait-max", "86400", "--", *argv]
        kw: dict = dict(env=env, cwd=cwd, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                        stderr=subprocess.DEVNULL, close_fds=True)
        if os.name == "nt":
            base = 0x00000200 | 0x08000000  # CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW
            try:
                proc = subprocess.Popen(cmd, creationflags=base | 0x01000000, **kw)  # breakaway
            except OSError:
                proc = subprocess.Popen(cmd, creationflags=base, **kw)
        else:
            proc = subprocess.Popen(cmd, start_new_session=True, **kw)
        _, ctime = proc_identity(proc.pid)
        marker.parent.mkdir(parents=True, exist_ok=True)
        marker.write_text(json.dumps({"pid": proc.pid, "ctime": ctime, "worktree": root}),
                          encoding="utf-8")
    print(f"heavy: warming {root} in the background (prio {WARM_PRIO})")
    return 0


def _median(values: list[float]) -> float:
    return statistics.median(values) if values else 0.0


def _num(value) -> float:
    try:
        return float(value)
    except (TypeError, ValueError):
        return 0.0


def cmd_report(args: list[str]) -> int:
    since = None
    if "--since" in args and args.index("--since") + 1 < len(args):
        since = args[args.index("--since") + 1]
    rows = _read_log(since)
    print(f"runs: {len(rows)}" + (f"  since: {since}" if since else ""))

    def agent_class(r: dict) -> str:
        agent = r.get("agent")
        if not agent:
            return "none"
        return "main" if agent == "main" else "subagent"

    def counts(title: str, keys: list[str]) -> None:
        print(title)
        tally: dict[str, int] = {}
        for k in keys:
            tally[k] = tally.get(k, 0) + 1
        for k in sorted(tally):
            print(f"  {k}: {tally[k]}")

    counts("by agent", [agent_class(r) for r in rows])
    counts("by kind", [str(r.get("kind")) for r in rows])
    print("outcomes")
    print(f"  exit 75: {sum(1 for r in rows if r.get('exit') == EXIT_QUEUE_TIMEOUT)}")
    waited_tally: dict[str, int] = {}
    for r in rows:
        if r.get("exit") == EXIT_QUEUE_TIMEOUT:
            k = str(r.get("waited_on") or "unknown")
            waited_tally[k] = waited_tally.get(k, 0) + 1
    for k in sorted(waited_tally):
        print(f"    waited_on {k}: {waited_tally[k]}")
    print(f"  broker_error: {sum(1 for r in rows if r.get('broker_error'))}")
    print(f"  fp_hit: {sum(1 for r in rows if r.get('fp_hit'))}")
    print(f"  fp_miss: {sum(1 for r in rows if r.get('fp_miss'))}")
    print(f"  warm: {sum(1 for r in rows if r.get('warm'))}")
    print("compiled per worktree")
    per: dict[str, int] = {}
    for r in rows:
        wt = str(r.get("worktree"))
        per[wt] = per.get(wt, 0) + (1 if r.get("compiled") else 0)
    for wt in sorted(per):
        print(f"  {wt}: {per[wt]}")
    print("median")
    for field in ("wait_lock_s", "wait_token_s", "run_s"):
        print(f"  {field}: {_median([_num(r.get(field)) for r in rows]):.1f}")
    try:
        hc = _cost_mod()
        if hc is not None:
            for line in hc.report_lines(rows, hc.read_jsonl(state_dir() / "admission.jsonl", since)):
                print(line)
    except Exception as exc:
        print(f"admission: unavailable ({exc})")
    return 0


def cmd_config(args: list[str]) -> int:
    """`config show` | `config set max_jobs N` | `config unset [max_jobs]`: the broker-side
    admission ceiling in `<state dir>/config.json`. It wins over NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS
    and reaches running requesters on their next admission."""
    hc = _cost_mod()
    usage = "usage: heavy.py config show | set max_jobs N | unset [max_jobs]"
    if hc is None:
        print("config: cost module unavailable", file=sys.stderr)
        return 1
    d = state_dir()
    sub = args[0] if args else "show"
    if sub == "show" and len(args) <= 1:
        cfg = hc.read_config(d)
        env = os.environ.get("NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS", "")
        cv = hc.config_max_jobs(d)
        print(f"file: {d / hc.CONFIG_NAME}")
        print(f"config: {json.dumps(cfg, sort_keys=True)}")
        print(f"max_jobs: file={cv if cv is not None else '-'} env={env or '-'} "
              f"effective={hc.dynamic_max_jobs()} (file > env > default {hc.DEFAULT_DYNAMIC_MAX_JOBS})")
        return 0
    if sub == "set" and len(args) == 3 and args[1] == "max_jobs":
        try:
            n = int(args[2])
        except ValueError:
            n = 0
        if n < 1:
            print("config: max_jobs must be an integer >= 1", file=sys.stderr)
            return 2
        hc.write_config({"max_jobs": n}, d)
        print(f"max_jobs = {n}")
        return 0
    if sub == "unset" and len(args) <= 2 and (len(args) == 1 or args[1] == "max_jobs"):
        hc.write_config({"max_jobs": None}, d)
        print("max_jobs unset")
        return 0
    print(usage, file=sys.stderr)
    return 2


def _may_write(directory) -> bool:
    """False when a newer broker version owns the shared state (heavy_broker_mark); fail-open."""
    mod = _sibling_mod("heavy_broker_mark")
    return mod is None or mod.may_write(directory)


def _claim_broker() -> None:
    """Mark this version as the current one, only when a launcher forwarded to this staged copy
    (a child it spawns directly is `__main__`) and the state dir is the machine's own."""
    if __name__ != "heavy_staged" or os.environ.get("NUCLEOS_HEAVY_DIR"):
        return
    mod = _sibling_mod("heavy_broker_mark")
    if mod is not None:
        mod.claim(state_dir())


def main(argv: list[str]) -> int:
    _claim_broker()
    try:
        if argv and argv[0] == "status":
            return cmd_status_json() if argv[1:] == ["--json"] else cmd_status()
        if argv and argv[0] == "probe":
            return cmd_probe()
        if argv and argv[0] == "--lanes-probe":
            return cmd_lanes_probe()
        if argv and argv[0] == "report":
            return cmd_report(argv[1:])
        if argv and argv[0] == "warm":
            return cmd_warm(argv[1:])
        if argv and argv[0] == "idle":
            return cmd_idle()
        if argv and argv[0] == "gc":
            return cmd_gc()
        if argv and argv[0] == "config":
            return cmd_config(argv[1:])
        if argv and argv[0] == "hold-worktree":
            try:
                return broker_run(argv[1:], held=True)
            finally:
                if os.environ.get("NUCLEOS_HEAVY") != "0":
                    release_session_slots(state_dir(), os.getpid())
                    maybe_sweep(state_dir())
        try:
            return leaf_run(argv)
        finally:
            if os.environ.get("NUCLEOS_HEAVY") != "0":
                maybe_sweep(state_dir())
    except KeyboardInterrupt:
        return 130


# Staged versions older than this, other than the current one, are pruned.
STAGED_KEEP_S = 86400.0

# Modules staged besides `heavy*.py`: the anomaly detector the broker spawns from its own directory
# (`_anomaly_trigger`) and every local module those files import. A staged broker without them
# runs with no detector at all. test_staged_broker_includes_dev_anomalies_and_its_imports keeps
# this list closed over local imports.
STAGED_EXTRA = ("dev_anomalies.py", "tree_autonomy_rate.py", "tree_view.py",
                "broker_view.py")


def _staged_broker() -> Path | None:
    """The master version of the broker, staged under `<dev home>/run/broker/<stamp>/`, or None to
    run this file as it is.

    Owner decision, 2026-10-27: one broker per machine, not one per worktree. Every worktree used
    to run its own `scripts/heavy.py`, so a broker fix reached a session only once its branch
    merged master, and sessions on different versions shared one queue. Now every copy forwards
    to master's, staged from the git objects (never a checkout), so it is refreshed by the first
    run after a land and needs no daemon. The staged files are master's `scripts/heavy*.py` plus
    STAGED_EXTRA (the anomaly detector and its local imports), read
    from master itself, so a module master adds later is staged too. A version is a directory
    written once and renamed into place, so a refresh never touches a version already in use.

    None (run locally) when NUCLEOS_HEAVY_LOCAL is set (the broker's tests, or trying a broker
    change), when NUCLEOS_HEAVY_DIR is set (an isolated broker is the code under test), when this
    file is already a staged copy, or when git cannot say what master holds."""
    if os.environ.get("NUCLEOS_HEAVY_LOCAL") or os.environ.get("NUCLEOS_HEAVY_DIR"):
        return None
    try:
        here = Path(__file__).resolve().parent
        root = _dev_home() / "run" / "broker"
        if here.parent == root.resolve():
            return None
        ref = os.environ.get("NUCLEOS_HEAVY_MASTER_REF") or "master"
        out = subprocess.run(
            ["git", "-C", str(here), "ls-tree", "--full-tree", ref, "--", "scripts/"],
            capture_output=True, text=True, timeout=20)
        if out.returncode != 0:
            return None
        blobs: dict[str, str] = {}
        for line in out.stdout.splitlines():
            meta, _, name = line.partition("	")
            parts = meta.split()
            base = name.rsplit("/", 1)[-1]
            if (len(parts) == 3 and parts[1] == "blob" and base.endswith(".py")
                    and (base.startswith("heavy") or base in STAGED_EXTRA)):
                blobs[base] = parts[2]
        if "heavy.py" not in blobs:
            return None
        stamp = hashlib.sha256(
            "".join(f"{n}={blobs[n]};" for n in sorted(blobs)).encode()).hexdigest()[:16]
        target = root / stamp
        if (target / "heavy.py").is_file():
            os.utime(target)  # in use: keep it out of the prune
        else:
            tmp = root / f".tmp-{stamp}-{os.getpid()}"
            tmp.mkdir(parents=True, exist_ok=True)
            for name, sha in blobs.items():
                blob = subprocess.run(
                    ["git", "-C", str(here), "cat-file", "blob", sha],
                    capture_output=True, timeout=20, check=True).stdout
                (tmp / name).write_bytes(blob)
            try:
                tmp.rename(target)
            except OSError:
                # Another run staged the same version first.
                shutil.rmtree(tmp, ignore_errors=True)
            _prune_staged(root, stamp)
        return target / "heavy.py" if (target / "heavy.py").is_file() else None
    except Exception:
        return None


def _prune_staged(root: Path, keep: str) -> None:
    """Remove staged versions other than `keep` that no run has used for STAGED_KEEP_S (every
    forwarded run touches its version), and leftover temp dirs of the same age."""
    try:
        now = time.time()
        for d in root.iterdir():
            if d.name != keep and d.is_dir() and now - d.stat().st_mtime > STAGED_KEEP_S:
                shutil.rmtree(d, ignore_errors=True)
    except OSError:
        pass


def _load_staged(path: Path):
    """The staged broker's `main`, or None when it cannot even load: a broken land must fall back
    to this copy, never stop the command (fail-open). It runs in this process, so the caller's
    pid, console and job object are the broker's, exactly as when it is run directly. This
    checkout's `scripts/` leaves sys.path, so the staged code imports only staged siblings."""
    import runpy

    here = str(Path(__file__).resolve().parent)
    saved = list(sys.path)
    sys.path[:] = [str(path.parent)] + [p for p in sys.path
                                        if p and Path(p).resolve() != Path(here)]
    try:
        entry = runpy.run_path(str(path), run_name="heavy_staged").get("main")
        if callable(entry):
            sys.argv[0] = str(path)
            return entry
    except Exception as exc:
        print(f"heavy: staged broker {path.parent.name} failed to load ({exc!r}); "
              "running this checkout's copy", file=sys.stderr)
    sys.path[:] = saved
    return None


if __name__ == "__main__":
    _staged = _staged_broker()
    _main = (_load_staged(_staged) if _staged else None) or main
    sys.exit(_main(sys.argv[1:]))
