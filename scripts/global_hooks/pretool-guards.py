"""PreToolUse dispatcher: runs the three global guards in ONE process.

Versioned source: scripts/global_hooks/ in the nucleos repository; the copy that runs is installed
in the user's ~/.claude/hooks, so edit here and copy.

Process spawn dominates hook latency on this machine, so heavy_guard.py (Bash, PowerShell, Agent,
Task) and no-sibling-worktree.py / bounded-grep.py (Bash, PowerShell) run in-process here, each
with the same stdin payload. Results combine like separate hooks: a deny wins; otherwise the
first non-empty output (e.g. heavy_guard's updatedInput) is passed through. A guard that crashes
is skipped (fail open) with a one-line note on stderr. A guard exiting 2 blocks with its stderr.

A hook that overruns its limit is cancelled and the command runs anyway, so no guard may start a
process, and an invocation that does not finish is reported by the next one (guard_trace).
"""
import contextlib
import importlib.util
import io
import json
import sys
from pathlib import Path

# The limit this script is registered under (settings-hooks.json), and the time the whole run
# allows itself inside it. It covers the sum of the guards' own budgets.
HOOK_TIMEOUT_SECONDS = 15
BUDGET_SECONDS = 12

HERE = Path(__file__).resolve().parent
HEAVY_GUARD = "C:/Projects/nucleos/scripts/heavy_guard.py"

GUARDS = [
    (HEAVY_GUARD, {"Bash", "PowerShell", "Agent", "Task"}),
    ((HERE / "no-sibling-worktree.py").as_posix(), {"Bash", "PowerShell"}),
    ((HERE / "bounded-grep.py").as_posix(), {"Bash", "PowerShell"}),
]


def run_guard(path, raw):
    """Run one guard's main() on `raw`; return (exit_code, stdout, stderr)."""
    name = "guard_" + path.rsplit("/", 1)[-1].replace("-", "_").removesuffix(".py")
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    out, err = io.StringIO(), io.StringIO()
    old_stdin = sys.stdin
    code = 0
    sys.stdin = io.StringIO(raw)
    try:
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            try:
                spec.loader.exec_module(mod)
                rc = mod.main()
                code = rc if isinstance(rc, int) else 0
            except SystemExit as exc:
                code = exc.code if isinstance(exc.code, int) else (0 if exc.code is None else 1)
    finally:
        sys.stdin = old_stdin
    return code, out.getvalue(), err.getvalue()


def is_deny(text):
    try:
        return json.loads(text)["hookSpecificOutput"].get("permissionDecision") == "deny"
    except Exception:
        return False


def begin_trace(payload):
    """A marker for this run, or None: tracing lives next to heavy_guard and is evidence only."""
    try:
        path = Path(HEAVY_GUARD).parent / "guard_trace.py"
        spec = importlib.util.spec_from_file_location("guard_trace_dispatcher", path)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        return mod.begin("pretool-guards", payload, BUDGET_SECONDS, HOOK_TIMEOUT_SECONDS,
                         mod.default_log_path())
    except Exception:
        return None


def run_guards(tool, raw, trace):
    passthrough = None
    for path, tools in GUARDS:
        if tool not in tools:
            continue
        if trace:
            trace.stage(path.rsplit("/", 1)[-1])
        try:
            code, out, err = run_guard(path, raw)
        except Exception as exc:  # fail open for this guard
            sys.stderr.write(f"pretool-guards: {path.rsplit('/', 1)[-1]} crashed: {exc!r}\n")
            continue
        if code == 2:
            sys.stderr.write(err)
            return 2
        if err:
            sys.stderr.write(err)
        if out.strip():
            if is_deny(out):
                sys.stdout.write(out)
                return 0
            if passthrough is None:
                passthrough = out
    if passthrough:
        sys.stdout.write(passthrough)
    return 0


def main():
    raw = sys.stdin.read()
    try:
        payload = json.loads(raw)
        tool = payload.get("tool_name")
    except Exception:
        return 0
    trace = begin_trace(payload)
    try:
        return run_guards(tool, raw, trace)
    finally:
        if trace:
            trace.finish()


if __name__ == "__main__":
    sys.exit(main())
