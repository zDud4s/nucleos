"""The sccache server dropping a compile is not a red (ticket #799), handled two ways for heavy.py.

Prevention (`ensure_server`): the sccache server starts on demand, as a child of whichever compile
first needs it, so it was born inside that run's kill-on-close job object and died with that run,
resetting the connection of every other job compiling through it. The broker starts it before it
makes the job.

Retry (`run`): a cargo child that failed on the client/server transport, with no rustc diagnostic
and no failed test, measured nothing. It runs once more without sccache and that exit is the
result.
"""

from __future__ import annotations

import os
import re
import subprocess
import sys

# What the sccache CLIENT prints when it loses the server. Only on its own `sccache: ` lines: the
# bare os error number (10054) also turns up in test output.
_TRANSPORT = (
    b"error reading compile response from server",
    b"Failed to read response header",
    b"Failed to send data to server",
)
_ANSI = re.compile(rb"\x1b\[[0-9;]*m")


class Watch:
    """Reads every output segment of one run and says whether only the transport failed."""

    def __init__(self) -> None:
        self.dropped = False
        self.diagnosed = False

    def tap(self, seg: bytes) -> None:
        line = _ANSI.sub(b"", seg).strip()
        if line.startswith(b"sccache: "):
            if any(m in line for m in _TRANSPORT):
                self.dropped = True
        elif line.startswith(b"error["):
            self.diagnosed = True
        elif line.startswith(b"error:"):
            # cargo's and nextest's own wrappers around the failed build say nothing of the code.
            if not (b"could not compile" in line
                    or b"process didn't exit successfully" in line
                    or (line.startswith(b"error: command `") and b"--no-run" in line)):
                self.diagnosed = True
        elif b"panicked at" in line or b"test result: FAILED" in line or line.startswith(b"FAIL ["):
            self.diagnosed = True

    def should_retry(self, code: int, stats: dict) -> bool:
        # A run the broker itself stopped keeps its own exit code and is not ours to repeat.
        stopped = any(stats.get(k) for k in ("stalled", "pressure", "preempted"))
        return code != 0 and not stopped and self.dropped and not self.diagnosed


def without_sccache(env: dict | None) -> dict:
    """An env where both empty variables override the `rustc-wrapper` of any cargo config."""
    out = dict(os.environ if env is None else env)
    out["RUSTC_WRAPPER"] = ""
    out["CARGO_BUILD_RUSTC_WRAPPER"] = ""
    return out


def run(run_child, argv: list[str], env: dict | None, job, row: dict, tap=None, **kw):
    """`run_child`, plus the one retry. Returns its (exit, stats); marks `row` when it retried."""
    watch = Watch()

    def both(seg: bytes) -> None:
        if tap is not None:
            tap(seg)
        watch.tap(seg)

    code, stats = run_child(argv, env, job, tap=both, **kw)
    if not watch.should_retry(code, stats):
        return code, stats
    sys.stderr.write(
        f"heavy: the sccache server dropped the compile (exit {code}, no rustc diagnostic); "
        "running the command once more with sccache disabled\n")
    sys.stderr.flush()
    row["sccache_retry"] = True
    row["sccache_first_exit"] = code
    code, again = run_child(argv, without_sccache(env), job, tap=tap, **kw)
    again["compiled"] = again["compiled"] or stats["compiled"]
    if "cpu_s" in stats and not job:  # with a job, the second reading already holds both runs
        again["cpu_s"] = round(again.get("cpu_s", 0) + stats["cpu_s"], 1)
    return code, again


def ensure_server(exe: str | None, env: dict) -> None:
    """Start the sccache server from the broker, outside the job its child will run in. A server
    already running makes this a quick no-op. Best effort: it never fails a job. Skipped for an
    isolated broker (NUCLEOS_HEAVY_DIR: the tests), which must not start machine-wide processes."""
    if not exe or env.get("RUSTC_WRAPPER") == "" or os.environ.get("NUCLEOS_HEAVY_DIR"):
        return
    try:
        subprocess.run(
            [exe, "--start-server"], env=env, stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=20,
            creationflags=0x08000000 if os.name == "nt" else 0)  # CREATE_NO_WINDOW
    except Exception:
        pass
