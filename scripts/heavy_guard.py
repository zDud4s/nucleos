"""PreToolUse hook (Bash, PowerShell, Agent): route heavy commands through the broker.

Reads the hook payload on stdin. For a heavy segment it either rewrites that segment
in place (`updatedInput`, never a permission decision) so it runs under the broker
`<main>/scripts/heavy.py`, or denies it (subagents may not run full builds/gates).

Fail-open: any bug, bad input or missing broker prints nothing and exits 0.
"""

import importlib.util
import json
import os
import re
import sys
from datetime import datetime, timezone
from pathlib import Path

HERE = Path(__file__).resolve().parent

# The hook limit this script is registered under, and the time it allows itself inside it.
HOOK_TIMEOUT_SECONDS = 15
BUDGET_SECONDS = 7

DENY_REASON = (
    "Full builds and gates belong to the orchestrator, once, at the end; "
    "run only your own tests with a filter (test_one), e.g. "
    "`cargo test -p nucleos-core <name>`."
)
DENY_CARGO = (
    "No subagent runs cargo (owner rule, 2026-10-05): not test, build, check, "
    "clippy, fmt, nor anything that calls it (gates.sh, select_tests.py --run, "
    "heavy.py). Stop and hand back the exact test_one command you would have "
    "run, e.g. `cargo test -p nucleos-core <names>`; the controller runs it. "
    "(nenhum subagente corre cargo: devolve o comando ao controlador)"
)
# Matched against the raw command, quotes included, so `sh -c 'cargo test'`,
# a full path to cargo.exe or an unparsable line cannot slip past. Lowercase
# only and bounded by word/dash, so `Cargo.toml`, `.cargo-target-*` and
# `CARGO_TARGET_DIR` do not trip it.
_CARGO_NAME = r"(?:cargo(?:-clippy)?|rustfmt|rustc)(?:\.exe)?"
_CARGO_WORD = re.compile(r"(?<![\w-])" + _CARGO_NAME + r"(?![\w-])")
# Used when the line parses: cargo only counts in COMMAND position (line start, after a
# separator, `--`, `-c '`, or a wrapper word, past env assignments and any path prefix), so a
# path (`.cargo/config.toml`) or prose (a commit message saying "cargo") is not a denial.
_CARGO_CMD = re.compile(
    r"(?:^|[;&|(`{\n]|\$\(|(?<=\s)--|(?<=\s)-(?:c|lc|command|Command))\s*"
    r"(?:\w+=\S*\s+)*[\"']?\s*(?:(?:time|exec|command|nohup|sudo|env|nice|call|start)\s+)*"
    r"(?:\w+=\S*\s+)*(?:[^\s\"';&|]*[/\\])?"
    + _CARGO_NAME + r"(?![\w\-/\\.])")


# The quoted value of a curl body flag is data, never a command: `-d '{"note":"x; cargo test"}'`.
_DATA_BODY = re.compile(
    r"""(?<=\s)(?:-d|--data(?:-raw|-binary|-ascii|-urlencode)?|--json)(?:\s+|=)"""
    r"""(?:'[^']*'|"(?:\\.|[^"\\])*")""")


def _runs_cargo(command, posix):
    """True when `command` names cargo/rustc/rustfmt as a program."""
    command = _DATA_BODY.sub(" -d X", command)
    try:
        _load_classify().split_segments(command, posix)
    except ValueError:
        # Unparsable (e.g. an unterminated quote): stay conservative, match anywhere.
        return bool(_CARGO_WORD.search(command))
    return bool(_CARGO_CMD.search(command))
_WARM = re.compile(r"heavy\.py\b.*\bwarm\b")
DENY_ISOLATION = (
    "Launching a subagent with isolation: worktree is not permitted here; "
    "work in the current checkout."
)

_BARE = re.compile(r"^[A-Za-z0-9_.\/+:@~][A-Za-z0-9_.\/+:@~-]*$")


def _bare_interpreter(py):
    """Interpreter token usable as a literal, unquoted program name.

    Claude Code's worktree isolation refuses a quoted (computed) program name, so a
    path with spaces falls back to its 8.3 short form, else to bare python/python3.
    Never raises: the hook must fail open."""
    fallback = "python" if sys.platform == "win32" else "python3"
    try:
        p = py.replace("\\", "/")
        if _BARE.match(p):
            return p
        if sys.platform == "win32" and os.path.isfile(py):
            import ctypes
            buf = ctypes.create_unicode_buffer(32768)
            n = ctypes.windll.kernel32.GetShortPathNameW(py, buf, len(buf))
            if 0 < n < len(buf):
                short = buf.value.replace("\\", "/")
                if _BARE.match(short):
                    return short
    except Exception:
        pass
    return fallback


def _load_classify():
    name = "heavy_classify"
    if name in sys.modules:
        return sys.modules[name]
    spec = importlib.util.spec_from_file_location(name, HERE / "heavy_classify.py")
    mod = importlib.util.module_from_spec(spec)
    sys.modules[name] = mod
    spec.loader.exec_module(mod)
    return mod


def _load_trace():
    """guard_trace, or None: tracing is evidence only and never stops the guard."""
    try:
        name = "guard_trace"
        if name not in sys.modules:
            spec = importlib.util.spec_from_file_location(name, HERE / "guard_trace.py")
            mod = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(mod)
            sys.modules[name] = mod
        return sys.modules[name]
    except Exception:
        return None


def can_match(payload):
    """True when some rule of `decide` could apply. String work only, so the common command
    reaches no checkout resolution and no classification. An unparsable command gets no
    rewrite, and the subagent cargo rule reads the raw text."""
    tool = payload.get("tool_name")
    tool_input = payload.get("tool_input")
    if not isinstance(tool_input, dict):
        return False
    if tool in ("Agent", "Task"):
        return tool_input.get("isolation") == "worktree"
    command = tool_input.get("command")
    if tool not in ("Bash", "PowerShell") or not isinstance(command, str) or not command.strip():
        return False
    posix = tool == "Bash"
    if payload.get("agent_id") and (_runs_cargo(command, posix) or _WARM.search(command)):
        return True
    hc = _load_classify()
    try:
        for start, end in split_segments(command, posix):
            seg = command[start:end]
            toks = _tokens(seg[_lead_end(seg, posix):], posix)
            if toks and hc.could_match(toks):
                return True
    except ValueError:
        return False
    return False


def split_segments(text, posix=True):
    return _load_classify().split_segments(text, posix)


def _lead_end(body, posix):
    return _load_classify().lead_end(body, posix)


def _tokens(segment, posix):
    return _load_classify().shell_tokens(segment, posix)


def _deny(reason):
    return {"hookSpecificOutput": {
        "hookEventName": "PreToolUse",
        "permissionDecision": "deny",
        "permissionDecisionReason": reason,
    }}


def decide(payload, main, broker_ok, py):
    """The hook output for `payload`, or None for 'say nothing'."""
    if not isinstance(payload, dict):
        return None
    tool = payload.get("tool_name")
    tool_input = payload.get("tool_input")
    if not isinstance(tool_input, dict):
        return None
    subagent = bool(payload.get("agent_id"))

    if tool in ("Agent", "Task"):
        if tool_input.get("isolation") == "worktree":
            return _deny(DENY_ISOLATION)
        return None
    if tool not in ("Bash", "PowerShell"):
        return None
    command = tool_input.get("command")
    if not isinstance(command, str) or not command.strip():
        return None
    if subagent and (_runs_cargo(command, tool == "Bash") or _WARM.search(command)):
        return _deny(DENY_CARGO)

    posix = tool == "Bash"
    hc = _load_classify()
    try:
        spans = split_segments(command, posix)
    except ValueError:
        return None

    judged = []
    # A script or Makefile is read relative to where the command runs, so a plain `cd`
    # before it is followed.
    cwd = payload.get("cwd") if isinstance(payload.get("cwd"), str) else None
    for start, end in spans:
        seg = command[start:end]
        try:
            toks = _tokens(seg[_lead_end(seg, posix):], posix)
        except ValueError:
            return None  # unparsable quoting: fail open, say nothing
        if toks and toks[0] == "export" and len(toks) > 1 and toks[1].startswith("PATH="):
            return None
        if toks and toks[0].lower() in ("cd", "pushd", "set-location", "sl") and len(toks) == 2:
            cwd = str(Path(cwd or os.getcwd()) / toks[1])
        judged.append((start, end, hc.classify(toks, cwd=cwd) if toks else hc.Verdict()))

    rewrites = []
    for start, end, v in judged:
        if subagent:
            # A cargo the raw-text check above could not see: inside a script or Makefile.
            if v.heavy and v.kind == "cargo":
                return _deny(DENY_CARGO)
            if v.gate or (v.heavy and not v.filtered):
                return _deny(DENY_REASON)
            if v.heavy and not v.wrapped:
                rewrites.append((start, end, 2, v))
        else:
            # A gate found inside a wrapper beside an unbrokered heavy command does not
            # excuse the wrapper: the heavy command is what the broker is for.
            if v.heavy and not v.wrapped and (not v.gate or v.via):
                rewrites.append((start, end, 1, v))

    if not rewrites or not broker_ok or main is None:
        return None

    agent = str(payload.get("agent_id")) if subagent else "main"
    broker = f'{_bare_interpreter(py)} "{Path(main).as_posix()}/scripts/heavy.py"'
    parts = []
    pos = 0
    for start, end, prio, v in rewrites:
        seg = command[start:end]
        body = seg.lstrip()
        lead = seg[:len(seg) - len(body)]
        stripped = body.rstrip()
        trail = body[len(stripped):]
        cut = _lead_end(stripped, posix)
        env = stripped[:cut].strip()
        rest = stripped[cut:].strip()
        # The broker spawns a program: a builtin (`eval`, `iex`) becomes a child shell and a
        # script runs through its interpreter.
        if v.drop_word:
            rest = re.sub(r"^\S+\s*", "", rest)
        if v.run_with:
            rest = f"{v.run_with} {rest}"
        envelope = f"{env} " if env else ""
        opts = f"--prio {prio} --agent {agent}"
        call = f"{broker} {opts} -- {rest}"
        # No `& ` call operator: a bare program path runs in PowerShell, and the
        # operator would make the program name non-literal for worktree isolation.
        parts.append(command[pos:start] + lead + envelope + call + trail)
        pos = end
    parts.append(command[pos:])
    updated = dict(tool_input)
    updated["command"] = "".join(parts)
    if subagent:
        # A queued wait is unbounded: in the background it never hits the tool timeout.
        updated["run_in_background"] = True
    return {"hookSpecificOutput": {
        "hookEventName": "PreToolUse",
        "updatedInput": updated,
    }}


def _deny_kind(out, command):
    """Why `decide` denied: cargo | gate | warm | isolation, or None when it did not deny."""
    try:
        spec = out["hookSpecificOutput"]
        if spec.get("permissionDecision") != "deny":
            return None
        reason = spec.get("permissionDecisionReason")
    except Exception:
        return None
    if reason == DENY_ISOLATION:
        return "isolation"
    if reason == DENY_REASON:
        return "gate"
    if reason == DENY_CARGO:
        # decide() answers DENY_CARGO for a warm too; tell them apart by the raw command.
        if _WARM.search(command) and not _runs_cargo(command, True):
            return "warm"
        return "cargo"
    return None


def _guard_log_path():
    # Same resolution as heavy.py state_dir().
    override = os.environ.get("NUCLEOS_HEAVY_DIR")
    base = Path(override) if override else Path.home() / ".nucleos" / "heavy"
    return base / "guard.jsonl"


def _log_deny(payload, out):
    """Append one JSON line per denial handed to a subagent. Evidence only: it must never
    change the decision, so every failure is swallowed."""
    try:
        if not payload.get("agent_id"):
            return
        tool_input = payload.get("tool_input")
        raw = tool_input.get("command") if isinstance(tool_input, dict) else None
        command = raw if isinstance(raw, str) else ""
        kind = _deny_kind(out, command)
        if kind is None:
            return
        line = json.dumps({
            "at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%fZ"),
            "session": payload.get("session_id"),
            "agent": payload.get("agent_id"),
            "agent_type": payload.get("agent_type"),
            "tool": payload.get("tool_name"),
            "command": command[:500],
            "reason": kind,
        }, ensure_ascii=False)
        path = _guard_log_path()
        path.parent.mkdir(parents=True, exist_ok=True)
        with open(path, "a", encoding="utf-8") as fh:
            fh.write(line + "\n")
    except Exception:
        pass


def _run(payload, trace):
    if not can_match(payload):
        return
    hc = _load_classify()
    cwd = payload.get("cwd") or os.getcwd()
    if trace:
        trace.stage("resolve_main")
    main_dir = hc.resolve_main(cwd, os.environ)
    # Registered at user level, so it also sees other repositories: act only on a
    # repository whose main checkout carries this workflow.
    if not main_dir or ("NUCLEOS_HEAVY_MAIN" not in os.environ
            and not (Path(main_dir) / "scripts" / "heavy_classify.py").is_file()):
        return
    broker_ok = bool(main_dir) and (Path(main_dir) / "scripts" / "heavy.py").is_file()
    if trace:
        trace.stage("decide")
    out = decide(payload, main_dir, broker_ok, sys.executable.replace("\\", "/"))
    if out is not None:
        _log_deny(payload, out)
        sys.stdout.write(json.dumps(out))


def main():
    trace = None
    try:
        payload = json.loads(sys.stdin.read())
        if not isinstance(payload, dict):
            return 0
        tracer = _load_trace()
        if tracer:
            trace = tracer.begin("heavy_guard", payload, BUDGET_SECONDS, HOOK_TIMEOUT_SECONDS,
                                 _guard_log_path())
        _run(payload, trace)
    except Exception as exc:  # fail-open: a hook bug must never block a command
        print(f"heavy_guard: {exc}", file=sys.stderr)
    finally:
        if trace:
            trace.finish()
    return 0


if __name__ == "__main__":
    sys.exit(main())
