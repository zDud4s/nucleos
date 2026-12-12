"""Start the sccache server outside every kill-on-close job (ticket #805).

Nothing started the sccache server explicitly: the first rustc wrapper client started it as a
descendant of that cargo child, i.e. inside that child's Windows job (heavy.make_kill_on_close_job,
JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, no breakaway). When that job ended or was killed (broker exit,
stall, pressure, preempt), the shared server (one port, every job) died with it and every other
job's compile failed with "error reading compile response from server ... os error 10054".
(Cause inferred from the code, not proven on a live server.)

`ensure_server(env)` runs before the cargo child exists and makes sure a server is listening on
SCCACHE_SERVER_PORT, started so that it is a member of no job of ours:
  1. CREATE_BREAKAWAY_FROM_JOB: works when the jobs we inherit set BREAKAWAY_OK (the broker's own
     children are spawned this way in `warm`). The server is spawned by sccache as a child of that
     client, so it is outside the job too.
  2. Otherwise a parent outside the job tree: WMI Win32_Process.Create (via PowerShell), whose
     process is a child of the WMI service. The env is not inherited there, so the SCCACHE_* vars
     are set on the command line through `cmd /c`.
Nothing here weakens kill-on-close for ordinary children. Best effort, fails open: no sccache,
server already up, timeout, any error: it returns a short status string and never raises.
Non-Windows: no-op.
"""

from __future__ import annotations

import os
import socket
import subprocess

CREATE_BREAKAWAY_FROM_JOB = 0x01000000
CREATE_NO_WINDOW = 0x08000000
START_TIMEOUT_S = 10.0
_FORWARD = ("SCCACHE_DIR", "SCCACHE_CACHE_SIZE", "SCCACHE_SERVER_PORT", "SCCACHE_LOG",
            "SCCACHE_IDLE_TIMEOUT", "SCCACHE_ERROR_LOG", "SCCACHE_CONF")


def server_up(port: int, timeout: float = 0.3) -> bool:
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=timeout):
            return True
    except OSError:
        return False


def _port(env: dict) -> int | None:
    try:
        return int(env.get("SCCACHE_SERVER_PORT") or "")
    except ValueError:
        return None


def _wait_up(port: int, deadline_s: float) -> bool:
    import time

    end = time.monotonic() + deadline_s
    while time.monotonic() < end:
        if server_up(port):
            return True
        time.sleep(0.1)
    return False


def _spawn_breakaway(exe: str, env: dict) -> bool:
    """Spawn `sccache --start-server` out of the inherited job. False when the job forbids it."""
    try:
        proc = subprocess.Popen(
            [exe, "--start-server"], env=env, stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, close_fds=True,
            creationflags=CREATE_BREAKAWAY_FROM_JOB | CREATE_NO_WINDOW)
    except OSError:
        return False
    try:
        proc.wait(timeout=START_TIMEOUT_S)
    except subprocess.TimeoutExpired:
        pass
    return True


def wmi_command(exe: str, env: dict) -> str:
    """The cmd line WMI runs: `cmd /c "set K=V&& ... "exe" --start-server"`."""
    sets = "".join(f'set "{k}={env[k]}"&& ' for k in _FORWARD if env.get(k))
    return f'cmd.exe /c {sets}"{exe}" --start-server'


def _spawn_wmi(exe: str, env: dict) -> bool:
    cmd = wmi_command(exe, env).replace("'", "''")
    ps = ("$r = Invoke-CimMethod -ClassName Win32_Process -MethodName Create "
          f"-Arguments @{{CommandLine='{cmd}'}}; exit [int]$r.ReturnValue")
    try:
        out = subprocess.run(
            ["powershell.exe", "-NoProfile", "-NonInteractive", "-Command", ps],
            stdin=subprocess.DEVNULL, capture_output=True, timeout=START_TIMEOUT_S,
            creationflags=CREATE_NO_WINDOW)
        return out.returncode == 0
    except Exception:
        return False


def ensure_server(env: dict, exe: str | None) -> str:
    """Make sure the sccache server is up and outside our jobs. Returns a status string:
    'skip' (not Windows / no exe / bad port), 'up' (already listening), 'breakaway', 'wmi',
    'failed'. Never raises."""
    try:
        if os.name != "nt" or not exe or os.environ.get("NUCLEOS_HEAVY_NO_SCCACHE_SERVER"):
            return "skip"  # the env switch keeps the broker's tests from starting a real server
        port = _port(env)
        if port is None:
            return "skip"
        if server_up(port):
            return "up"
        if _spawn_breakaway(exe, env) and _wait_up(port, 1.0):
            return "breakaway"
        if server_up(port):
            return "breakaway"
        if _spawn_wmi(exe, env) and _wait_up(port, START_TIMEOUT_S):
            return "wmi"
        return "failed"
    except Exception:
        return "failed"
