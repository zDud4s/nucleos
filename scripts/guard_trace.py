"""Evidence that a PreToolUse guard did not finish inside its hook limit.

A hook that overruns is cancelled and the command runs anyway, with nothing said. So each guard
writes a marker when it starts and removes it when it finishes; the next guard that finds a marker
whose process is gone, or that is older than the hook limit, appends one line to guard.jsonl.

No timers, no threads, no subprocess. Every failure here is swallowed: tracing never changes a
guard's decision.
"""

import json
import os
import sys
import time
import uuid
from datetime import datetime, timezone
from pathlib import Path

MARKER_DIR = "guard-markers"
_MAX_COMMAND = 500


def default_log_path():
    # Same resolution as heavy_guard._guard_log_path.
    override = os.environ.get("NUCLEOS_HEAVY_DIR")
    base = Path(override) if override else Path.home() / ".nucleos" / "heavy"
    return base / "guard.jsonl"


def _alive(pid):
    """Whether `pid` runs. Unsure counts as alive: the age rule still catches the marker."""
    try:
        if os.name == "nt":
            # Not os.kill(pid, 0): on Windows that terminates the process.
            import ctypes
            from ctypes import wintypes
            k = ctypes.WinDLL("kernel32", use_last_error=True)
            k.OpenProcess.restype = wintypes.HANDLE
            k.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
            k.GetExitCodeProcess.argtypes = [wintypes.HANDLE, ctypes.POINTER(wintypes.DWORD)]
            k.CloseHandle.argtypes = [wintypes.HANDLE]
            handle = k.OpenProcess(0x1000, False, pid)  # PROCESS_QUERY_LIMITED_INFORMATION
            if not handle:
                return ctypes.get_last_error() != 87  # ERROR_INVALID_PARAMETER: no such pid
            try:
                code = wintypes.DWORD()
                if not k.GetExitCodeProcess(handle, ctypes.byref(code)):
                    return True
                return code.value == 259  # STILL_ACTIVE
            finally:
                k.CloseHandle(handle)
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False
    except Exception:
        return True


def _append(log_path, event, record, **extra):
    line = {"at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%fZ"), "event": event}
    for key in ("guard", "tool", "command", "session", "stage"):
        line[key] = record.get(key)
    line.update(extra)
    log_path.parent.mkdir(parents=True, exist_ok=True)
    with open(log_path, "a", encoding="utf-8") as fh:
        fh.write(json.dumps(line, ensure_ascii=False) + "\n")


def _say(text):
    try:
        print(f"guard_trace: {text}", file=sys.stderr)
    except Exception:
        pass


def _reap(marker, log_path, hook_timeout):
    """Report and remove `marker` when the invocation that wrote it cannot finish it."""
    try:
        record = json.loads(marker.read_text(encoding="utf-8"))
        started = float(record["started"])
        pid = int(record["pid"])
        limit = float(record.get("timeout") or hook_timeout)
    except Exception:
        # Half written (or being written right now): only its age can tell.
        record, pid, limit = {}, None, hook_timeout
        started = marker.stat().st_mtime
    age = time.time() - started
    if age <= limit and (pid is None or _alive(pid)):
        return
    # The rename is the claim: of two sessions sweeping at once, one reports.
    claimed = marker.with_name(f"{marker.name}.{os.getpid()}.claimed")
    os.rename(marker, claimed)
    try:
        _append(log_path, "unfinished", record, age_seconds=round(age, 1), timeout_seconds=limit)
        _say(f"{record.get('guard') or 'a guard'} did not finish for "
             f"{record.get('tool')}: {record.get('command')!r}")
    finally:
        claimed.unlink()


def sweep(log_path, hook_timeout):
    try:
        for marker in (Path(log_path).parent / MARKER_DIR).glob("*.json"):
            try:
                _reap(marker, Path(log_path), hook_timeout)
            except Exception:
                pass
    except Exception:
        pass


class Trace:
    def __init__(self, record, budget, log_path):
        self.record = record
        self.budget = budget
        self.log_path = log_path
        self.started = time.monotonic()
        name = f"{record['pid']}-{uuid.uuid4().hex}.json"
        self.marker = log_path.parent / MARKER_DIR / name

    def _write(self):
        try:
            self.marker.parent.mkdir(parents=True, exist_ok=True)
            self.marker.write_text(json.dumps(self.record), encoding="utf-8")
        except Exception:
            pass

    def stage(self, name):
        """Name what is about to run, so an unfinished line says where it stopped."""
        self.record["stage"] = name
        self._write()

    def finish(self):
        try:
            took = time.monotonic() - self.started
            if took > self.budget:
                _say(f"{self.record['guard']} took {took:.1f} s, over its {self.budget} s budget")
                _append(self.log_path, "over_budget", self.record,
                        seconds=round(took, 1), budget_seconds=self.budget)
        except Exception:
            pass
        try:
            self.marker.unlink()
        except Exception:
            pass


def begin(guard, payload, budget, hook_timeout, log_path):
    """Sweep what earlier invocations left, then mark this one. None when tracing cannot work."""
    try:
        log_path = Path(log_path)
        sweep(log_path, hook_timeout)
        tool_input = payload.get("tool_input")
        command = tool_input.get("command") if isinstance(tool_input, dict) else None
        record = {
            "guard": guard,
            "tool": payload.get("tool_name"),
            "command": command[:_MAX_COMMAND] if isinstance(command, str) else "",
            "session": payload.get("session_id"),
            "stage": "start",
            "pid": os.getpid(),
            "started": time.time(),
            "timeout": hook_timeout,
        }
        trace = Trace(record, budget, log_path)
        trace._write()
        return trace
    except Exception:
        return None
