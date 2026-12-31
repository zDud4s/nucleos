"""Keeper of one brokered verification unit, outliving the daemon that started it.

`launch <base> argv...` starts the keeper detached, without any handle of the daemon, and returns once
it owns the job. `keep <base> argv...` holds the lock on `<base>.lock` while the command runs, writes
its output to `<base>.log` and its exit code to `<base>.exit`.
"""

import os
import subprocess
import sys
import time

CREATE_NO_WINDOW = 0x08000000
CREATE_BREAKAWAY_FROM_JOB = 0x01000000


def publish(path, text):
    """Writes `path` whole: a reader never sees half of it."""
    with open(path + ".tmp", "w", encoding="ascii") as out:
        out.write(text)
    os.replace(path + ".tmp", path)


def git_bash(program):
    """A bare `bash`/`sh` on Windows means Git's, not the WSL launcher in System32."""
    stem, ext = os.path.splitext(program)
    if os.name != "nt" or stem.lower() not in ("bash", "sh") or ext.lower() not in ("", ".exe"):
        return program
    roots = []
    for entry in os.environ.get("PATH", "").split(os.pathsep):
        if entry and os.path.isfile(os.path.join(entry, "git.exe")):
            root = os.path.dirname(entry.rstrip("\\/"))
            if os.path.basename(root).lower() == "mingw64":
                root = os.path.dirname(root)
            roots.append(root)
    for name in ("ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"):
        if os.environ.get(name):
            roots.append(os.path.join(os.environ[name], "Git"))
    for root in roots:
        if os.path.isfile(os.path.join(root, "bin", "bash.exe")):
            return os.path.join(root, "bin", stem.lower() + ".exe")
    return program


def lock(handle):
    if os.name == "nt":
        import msvcrt

        handle.seek(0)
        msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
    else:
        import fcntl

        fcntl.flock(handle.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)


def group_cpu():
    """CPU time, in microseconds, of the keeper's process group, each member with the children it
    reaped. None where there is no /proc."""
    group, ticks, found = os.getpgrp(), 0, False
    try:
        entries = os.listdir("/proc")
    except OSError:
        return None
    for entry in entries:
        try:
            with open(f"/proc/{entry}/stat", "rb") as stat:
                # Fields after the command name, which may hold spaces and parentheses:
                # state ppid pgrp ... utime(11) stime cutime cstime(14).
                fields = stat.read().rpartition(b")")[2].split()
        except OSError:
            continue
        if len(fields) > 14 and int(fields[2]) == group:
            found = True
            ticks += sum(int(field) for field in fields[11:15])
    return ticks * 1_000_000 // os.sysconf("SC_CLK_TCK") if found else None


def cpu_meter():
    """Returns a reader of the CPU time, in microseconds, the whole tree has used: the daemon reads
    it for a tree it did not start. Windows: puts the keeper in a job object of its own, which dies
    with it. Elsewhere the keeper's process group is read."""
    if os.name != "nt":
        return group_cpu
    import ctypes
    from ctypes import wintypes

    class Accounting(ctypes.Structure):
        _fields_ = [
            ("user", ctypes.c_longlong),
            ("kernel", ctypes.c_longlong),
            ("period_user", ctypes.c_longlong),
            ("period_kernel", ctypes.c_longlong),
            ("page_faults", wintypes.DWORD),
            ("processes", wintypes.DWORD),
            ("active", wintypes.DWORD),
            ("terminated", wintypes.DWORD),
        ]

    class Limits(ctypes.Structure):
        # JOBOBJECT_EXTENDED_LIMIT_INFORMATION.
        _fields_ = [
            ("process_time", ctypes.c_longlong),
            ("job_time", ctypes.c_longlong),
            ("flags", wintypes.DWORD),
            ("min_working_set", ctypes.c_size_t),
            ("max_working_set", ctypes.c_size_t),
            ("active_processes", wintypes.DWORD),
            ("affinity", ctypes.c_size_t),
            ("priority", wintypes.DWORD),
            ("scheduling", wintypes.DWORD),
            ("io", ctypes.c_ulonglong * 6),
            ("memory", ctypes.c_size_t * 4),
        ]

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.SetInformationJobObject.argtypes = [
        wintypes.HANDLE,
        ctypes.c_int,
        ctypes.c_void_p,
        wintypes.DWORD,
    ]
    kernel32.CreateJobObjectW.restype = wintypes.HANDLE
    kernel32.CreateJobObjectW.argtypes = [ctypes.c_void_p, wintypes.LPCWSTR]
    kernel32.GetCurrentProcess.restype = wintypes.HANDLE
    kernel32.AssignProcessToJobObject.argtypes = [wintypes.HANDLE, wintypes.HANDLE]
    kernel32.QueryInformationJobObject.argtypes = [
        wintypes.HANDLE,
        ctypes.c_int,
        ctypes.c_void_p,
        wintypes.DWORD,
        ctypes.c_void_p,
    ]
    job = kernel32.CreateJobObjectW(None, None)
    if not job:
        return lambda: None
    # KILL_ON_JOB_CLOSE: whatever the command left running, or a killed keeper's whole tree, dies
    # with the keeper. 9 is JobObjectExtendedLimitInformation.
    limits = Limits(flags=0x2000)
    kernel32.SetInformationJobObject(job, 9, ctypes.byref(limits), ctypes.sizeof(limits))
    if not kernel32.AssignProcessToJobObject(job, kernel32.GetCurrentProcess()):
        return lambda: None

    def read():
        info = Accounting()
        # 1 is JobObjectBasicAccountingInformation; times are in 100 ns.
        if not kernel32.QueryInformationJobObject(job, 1, ctypes.byref(info), ctypes.sizeof(info), None):
            return None
        return (info.user + info.kernel) // 10

    return read


def launch(base, argv):
    command = [sys.executable, "-I", os.path.abspath(__file__), "keep", base, *argv]
    if os.name == "nt":
        # No std handle is named, so no handle of this process is inherited: the daemon's pipes
        # and sockets do not follow the keeper.
        try:
            child = subprocess.Popen(
                command, close_fds=True, creationflags=CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB
            )
        except OSError:
            # A job that refuses breakaway keeps the keeper inside it.
            child = subprocess.Popen(command, close_fds=True, creationflags=CREATE_NO_WINDOW)
    else:
        child = subprocess.Popen(
            command,
            start_new_session=True,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
    while not os.path.exists(base + ".pid"):
        if child.poll() is not None:
            return 0 if os.path.exists(base + ".pid") else 1
        time.sleep(0.02)
    return 0


def keep(base, argv):
    with open(base + ".lock", "a+b") as held:
        lock(held)
        # Published after the lock: a pid beside a free lock is a dead keeper.
        publish(base + ".pid", str(os.getpid()))
        cpu = cpu_meter()
        try:
            with open(base + ".log", "ab") as log:
                child = subprocess.Popen(
                    [git_bash(argv[0]), *argv[1:]],
                    stdin=subprocess.DEVNULL,
                    stdout=log,
                    stderr=log,
                    creationflags=CREATE_NO_WINDOW if os.name == "nt" else 0,
                )
                code = wait(base, child, cpu)
            if os.name == "nt" and code >= 2**31:
                code -= 2**32
            # A negative code off Windows is a signal: there is no exit code.
            result = "" if os.name != "nt" and code < 0 else str(code)
        except OSError as error:
            result = f"error failed to start gate command: {error}"
        publish(base + ".exit", result)
    return 0


def wait(base, child, cpu):
    """Waits for `child`, recording the CPU time its tree has used once a second."""
    while True:
        try:
            return child.wait(timeout=1)
        except subprocess.TimeoutExpired:
            used = cpu()
            if used is None:
                continue
            try:
                publish(base + ".cpu", str(used))
            except OSError:
                # The daemon was reading it: the next second writes it again.
                pass


def main(argv):
    mode, base, command = argv[0], argv[1], argv[2:]
    return launch(base, command) if mode == "launch" else keep(base, command)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
