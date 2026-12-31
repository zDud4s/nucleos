"""`unittest discover` with a time limit on every test (stdlib only, Windows and POSIX).

    python scripts/heavy_tests/run_bounded.py -s scripts/heavy_tests -p 'test_*.py' [--timeout S]

A test that runs past the limit is named on stderr, every thread's stack is dumped, the processes
the run started are killed and the run exits 1. The limit also covers discovery, class and module
fixtures, and the shutdown after the last test. NUCLEOS_TEST_TIMEOUT_S overrides the default.

Without it a hung test holds the gate for hours at no CPU: a blocking `communicate()` whose pipe a
surviving grandchild keeps open never returns (on Windows `subprocess.run(timeout=)` itself does
that after killing the child).
"""
from __future__ import annotations

import argparse
import faulthandler
import os
import signal
import sys
import threading
import time
import unittest
import uuid

DEFAULT_TIMEOUT_S = 900.0
MARK = "NUCLEOS_TEST_RUN"

# Bound here: the watchdog must keep working while a test patches these.
_now = time.monotonic
_exit = os._exit
_write = os.write
_kill = os.kill


def _job_for_this_process():
    """Windows: put this process in a kill-on-close job, so every descendant (orphans included)
    dies when it exits. BREAKAWAY_OK keeps a child that asks to leave (the sccache server) able to.
    The handle is never closed; the process exit does that."""
    import ctypes
    from ctypes import wintypes

    class Basic(ctypes.Structure):
        _fields_ = [("PerProcessUserTimeLimit", ctypes.c_int64),
                    ("PerJobUserTimeLimit", ctypes.c_int64), ("LimitFlags", wintypes.DWORD),
                    ("MinimumWorkingSetSize", ctypes.c_size_t),
                    ("MaximumWorkingSetSize", ctypes.c_size_t),
                    ("ActiveProcessLimit", wintypes.DWORD), ("Affinity", ctypes.c_size_t),
                    ("PriorityClass", wintypes.DWORD), ("SchedulingClass", wintypes.DWORD)]

    class Extended(ctypes.Structure):
        _fields_ = [("Basic", Basic), ("IoInfo", ctypes.c_uint64 * 6),
                    ("ProcessMemoryLimit", ctypes.c_size_t), ("JobMemoryLimit", ctypes.c_size_t),
                    ("PeakProcessMemoryUsed", ctypes.c_size_t),
                    ("PeakJobMemoryUsed", ctypes.c_size_t)]

    k = ctypes.WinDLL("kernel32", use_last_error=True)
    k.CreateJobObjectW.restype = wintypes.HANDLE
    k.CreateJobObjectW.argtypes = [ctypes.c_void_p, wintypes.LPCWSTR]
    k.SetInformationJobObject.argtypes = [wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p,
                                          wintypes.DWORD]
    k.GetCurrentProcess.restype = wintypes.HANDLE
    k.AssignProcessToJobObject.argtypes = [wintypes.HANDLE, wintypes.HANDLE]
    job = k.CreateJobObjectW(None, None)
    info = Extended()
    info.Basic.LimitFlags = 0x2000 | 0x0800  # KILL_ON_JOB_CLOSE | BREAKAWAY_OK
    if (not job
            or not k.SetInformationJobObject(job, 9, ctypes.byref(info), ctypes.sizeof(info))
            or not k.AssignProcessToJobObject(job, k.GetCurrentProcess())):
        sys.stderr.write(f"run_bounded: no job object (error {ctypes.get_last_error()}); "
                         "a hung test's child processes may survive it\n")


def _posix_descendants(mark: str) -> set[int]:
    """Children by parent pid, plus any process carrying `mark` in its environment (/proc on Linux,
    `ps -E` on macOS), which finds the orphans a parent-pid walk has lost."""
    import subprocess

    found: set[int] = set()
    try:
        table = subprocess.run(["ps", "-A", "-o", "pid=", "-o", "ppid="], capture_output=True,
                               text=True, stdin=subprocess.DEVNULL, timeout=10).stdout
        pairs = [tuple(map(int, line.split())) for line in table.splitlines() if line.strip()]
    except Exception:
        pairs = []
    frontier = {os.getpid()}
    while frontier:
        frontier = {pid for pid, ppid in pairs if ppid in frontier and pid not in found}
        found |= frontier
    try:
        for name in os.listdir("/proc"):
            if not name.isdigit():
                continue
            try:
                with open(f"/proc/{name}/environ", "rb") as f:
                    env = f.read().split(b"\0")
            except OSError:
                continue
            if any(e.startswith(f"{MARK}=".encode()) and mark.encode() in e for e in env):
                found.add(int(name))
    except OSError:
        pass
    if sys.platform == "darwin":
        try:
            listing = subprocess.run(["ps", "-A", "-E", "-ww", "-o", "pid=", "-o", "command="],
                                     capture_output=True, text=True, errors="replace",
                                     stdin=subprocess.DEVNULL, timeout=10).stdout
            found |= {int(line.split()[0]) for line in listing.splitlines() if mark in line}
        except Exception:
            pass
    found.discard(os.getpid())
    return found


class Watchdog:
    def __init__(self, limit: float, mark: str) -> None:
        self.limit = limit
        self.mark = mark
        self.arm("discovery")

    def arm(self, label: str) -> None:
        self.label = label
        self.deadline = _now() + self.limit
        # Backstop in a C thread, should the Python one never get the GIL.
        faulthandler.dump_traceback_later(self.limit + 60, exit=True, file=sys.__stderr__)

    def start(self) -> None:
        threading.Thread(target=self._watch, name="test-watchdog", daemon=True).start()

    def _watch(self) -> None:
        pause = threading.Event()
        while _now() < self.deadline:
            pause.wait(min(0.2, self.limit / 10))
        try:
            _write(2, (f"\nTIMEOUT: {self.label} ran past {self.limit:g}s; dumping stacks and "
                       "killing the run\n").encode("utf-8", "replace"))
            faulthandler.dump_traceback(file=sys.__stderr__, all_threads=True)
            if os.name != "nt":  # on Windows the job object kills them as this process exits
                for pid in _posix_descendants(self.mark):
                    try:
                        _kill(pid, signal.SIGKILL)
                    except OSError:
                        pass
        finally:
            _exit(1)


def result_class(dog: Watchdog) -> type:
    class BoundedResult(unittest.TextTestResult):
        def startTest(self, test):
            dog.arm(test.id())
            super().startTest(test)

        def stopTest(self, test):
            super().stopTest(test)
            dog.arm(f"the code after {test.id()}")

    return BoundedResult


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("-s", "--start-directory", default=".")
    ap.add_argument("-p", "--pattern", default="test*.py")
    ap.add_argument("--timeout", type=float,
                    default=float(os.environ.get("NUCLEOS_TEST_TIMEOUT_S") or DEFAULT_TIMEOUT_S))
    args = ap.parse_args(argv)

    # A tree's gate unit runs these tests with the daemon's tree target dir set; the fake cargo
    # runs they make must not inherit it. A test that means it sets it itself.
    os.environ.pop("NUCLEOS_TREE_TARGET_DIR", None)
    mark = uuid.uuid4().hex
    os.environ[MARK] = f"{os.environ.get(MARK, '')}:{mark}"  # a nested run keeps the outer one's
    if os.name == "nt":
        _job_for_this_process()
    sys.path[0] = os.getcwd()  # what `python -m unittest` has there, not this file's directory

    dog = Watchdog(args.timeout, mark)
    dog.start()
    suite = unittest.defaultTestLoader.discover(args.start_directory, pattern=args.pattern)
    runner = unittest.TextTestRunner(resultclass=result_class(dog),
                                     warnings=None if sys.warnoptions else "default")
    result = runner.run(suite)
    if not result.wasSuccessful():
        return 1
    return 0 if result.testsRun or result.skipped else 5


if __name__ == "__main__":
    sys.exit(main())
