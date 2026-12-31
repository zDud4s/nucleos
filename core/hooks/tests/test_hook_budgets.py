"""Every hook's own budget is strictly below the timeout its settings entry has.

Reads the timeouts from the Rust that writes them, and from `.claude/settings.json` when the
checkout has one (it is generated and ignored). Run with `python core/hooks/tests/<this file>`.
"""

import importlib.util
import json
import re
import sys
from pathlib import Path

HOOKS = Path(__file__).resolve().parent.parent
ROOT = HOOKS.parent.parent
AUTOPILOT = ROOT / "core" / "src" / "governance"

# Claude Code's own timeout for a command hook whose entry has none.
CLI_DEFAULT_SECONDS = {"UserPromptSubmit": 30}
CLI_DEFAULT_OTHER_SECONDS = 600

failures = []


def check(condition, message):
    if not condition:
        failures.append(message)


def load(name):
    spec = importlib.util.spec_from_file_location(name, HOOKS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def rust_seconds(path, name):
    found = re.search(rf"const {name}: u64 = ([0-9_]+);", path.read_text(encoding="utf-8"))
    check(found is not None, f"{path.name} no longer declares {name}")
    return int(found.group(1).replace("_", "")) if found else 0


def default_timeout(event):
    return CLI_DEFAULT_SECONDS.get(event, CLI_DEFAULT_OTHER_SECONDS)


def main():
    sys.dont_write_bytecode = True
    ask = load("ask_daemon")
    devtime = load("devtime_session")
    stop_timer = load("stop_timer")
    budgets = ask.HOOK_BUDGET_SECONDS

    autopilot = AUTOPILOT / "autopilot.rs"
    tool_timeout = rust_seconds(autopilot, "HOOK_TIMEOUT_SECONDS")
    for event in ("PreToolUse", "PostToolUse", "PostToolUseFailure"):
        check(0 < budgets[event] < tool_timeout, f"{event}: {budgets[event]} >= {tool_timeout}")

    # These entries are written without a timeout, so the CLI's default is the limit.
    source = autopilot.read_text(encoding="utf-8")
    for function in ("session_hook_entry", "session_start_entry"):
        body = re.search(rf"fn {function}\(\).*?\n\}}\n", source, re.DOTALL)
        check(body is not None, f"autopilot.rs no longer has {function}")
        check(body is None or '"timeout"' not in body.group(0),
              f"{function} now carries a timeout: hold its budgets against that instead")
    for event in ("Stop", "SubagentStop", "UserPromptSubmit", "SessionStart"):
        limit = default_timeout(event)
        check(0 < budgets[event] < limit, f"{event}: {budgets[event]} >= {limit}")

    stop_timeout = rust_seconds(AUTOPILOT / "autopilot" / "stop_timer.rs", "TIMEOUT_SECONDS")
    check(0 < stop_timer.BUDGET_SECONDS < stop_timeout,
          f"stop_timer: {stop_timer.BUDGET_SECONDS} >= {stop_timeout}")
    devtime_timeout = rust_seconds(AUTOPILOT / "autopilot" / "devtime_session.rs", "TIMEOUT_SECONDS")
    check(0 < devtime.TOKEN_SECONDS < devtime.BUDGET_SECONDS < devtime_timeout,
          f"devtime_session: {devtime.BUDGET_SECONDS} >= {devtime_timeout}")

    # The deliberately long waits must not be shortened by the budget.
    check(budgets["PreToolUse"] > ask.ASK_WAIT_TIMEOUT_SECONDS,
          "the PreToolUse budget would cut the wait for a person's answer")

    settings_path = ROOT / ".claude" / "settings.json"
    if settings_path.is_file():
        settings = json.loads(settings_path.read_text(encoding="utf-8"))
        for event, entries in (settings.get("hooks") or {}).items():
            for entry in entries:
                for hook in entry.get("hooks") or []:
                    command = hook.get("command") or ""
                    if "ask_daemon.py" in command:
                        budget = budgets.get(event, budgets["PreToolUse"])
                    elif "stop_timer.py" in command:
                        budget = stop_timer.BUDGET_SECONDS
                    elif "devtime_session.py" in command:
                        budget = devtime.BUDGET_SECONDS
                    else:
                        continue
                    limit = hook.get("timeout") or default_timeout(event)
                    check(budget < limit, f"settings.json {event}: budget {budget} >= {limit}")

    for failure in failures:
        print(f"FAIL: {failure}")
    print("ok" if not failures else f"{len(failures)} failure(s)")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
