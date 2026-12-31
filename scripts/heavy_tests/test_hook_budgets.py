"""A hook must never time out: each guard declares a budget below the limit it is registered
under, no inner wait adds up past it, and no guard starts a process."""

import ast
import json
import re
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent.parent
HOOKS = SCRIPTS / "global_hooks"

DISPATCHER = HOOKS / "pretool-guards.py"
# What the dispatcher runs in-process, and what heavy_guard loads.
RUN_BY_DISPATCHER = [SCRIPTS / "heavy_guard.py", HOOKS / "no-sibling-worktree.py",
                     HOOKS / "bounded-grep.py"]
LOADED = [SCRIPTS / "heavy_classify.py", SCRIPTS / "guard_trace.py"]
ALL_SOURCES = [DISPATCHER, *RUN_BY_DISPATCHER, *LOADED]

VENDORED_SETTINGS = HOOKS / "settings-hooks.json"
REAL_SETTINGS = Path.home() / ".claude" / "settings.json"


def tree(path):
    return ast.parse(path.read_text(encoding="utf-8"), filename=str(path))


def constant(path, name):
    for node in tree(path).body:
        if (isinstance(node, ast.Assign) and isinstance(node.value, ast.Constant)
                and any(isinstance(t, ast.Name) and t.id == name for t in node.targets)):
            return node.value.value
    raise AssertionError(f"{path.name} declares no {name}")


def inner_timeouts(path):
    """Every `timeout=` argument in the source; one that is not a literal cannot be summed."""
    found = []
    for node in ast.walk(tree(path)):
        if isinstance(node, ast.Call):
            for kw in node.keywords:
                if kw.arg == "timeout":
                    if not isinstance(kw.value, ast.Constant):
                        raise AssertionError(f"{path.name}:{node.lineno} non-literal timeout")
                    found.append(kw.value.value)
    return found


def guard_limits(settings):
    """(command, timeout) of each PreToolUse hook that runs one of these guards."""
    data = json.loads(settings.read_text(encoding="utf-8-sig"))
    names = "|".join(re.escape(p.name) for p in (DISPATCHER, *RUN_BY_DISPATCHER))
    out = []
    for entry in (data.get("hooks") or {}).get("PreToolUse") or []:
        for hook in entry.get("hooks") or []:
            command = hook.get("command") or ""
            if re.search(names, command):
                out.append((command, hook.get("timeout")))
    return out


class HookBudgetTests(unittest.TestCase):
    def check_settings(self, settings):
        for command, timeout in guard_limits(settings):
            self.assertIsNotNone(timeout, f"{settings}: no timeout on {command}")
            for source in (DISPATCHER, *RUN_BY_DISPATCHER):
                if source.name in command:
                    self.assertLess(constant(source, "BUDGET_SECONDS"), timeout, source.name)

    def test_vendored_settings_register_the_dispatcher_above_its_budget(self):
        limits = guard_limits(VENDORED_SETTINGS)
        self.assertTrue(limits)
        self.check_settings(VENDORED_SETTINGS)
        for _, timeout in limits:
            self.assertEqual(timeout, constant(DISPATCHER, "HOOK_TIMEOUT_SECONDS"))
            self.assertEqual(timeout, constant(SCRIPTS / "heavy_guard.py", "HOOK_TIMEOUT_SECONDS"))

    def test_installed_settings_stay_above_the_budgets(self):
        if not REAL_SETTINGS.is_file():
            self.skipTest("no ~/.claude/settings.json")
        self.check_settings(REAL_SETTINGS)

    def test_the_guards_budgets_fit_inside_the_dispatchers(self):
        total = sum(constant(p, "BUDGET_SECONDS") for p in RUN_BY_DISPATCHER)
        self.assertLess(total, constant(DISPATCHER, "BUDGET_SECONDS"))
        self.assertLess(constant(DISPATCHER, "BUDGET_SECONDS"),
                        constant(DISPATCHER, "HOOK_TIMEOUT_SECONDS"))

    def test_inner_timeouts_sum_below_the_budget(self):
        heavy = [SCRIPTS / "heavy_guard.py", *LOADED]
        self.assertLess(sum(t for p in heavy for t in inner_timeouts(p)),
                        constant(SCRIPTS / "heavy_guard.py", "BUDGET_SECONDS"))
        for path in (DISPATCHER, *RUN_BY_DISPATCHER[1:]):
            self.assertLess(sum(inner_timeouts(path)), constant(path, "BUDGET_SECONDS"), path.name)

    def test_no_guard_can_start_a_process(self):
        banned_modules = {"subprocess", "multiprocessing", "pty"}
        banned_os = re.compile(r"^(system|popen|fork\w*|spawn\w+|exec\w+|posix_spawn\w*|startfile)$")
        for path in ALL_SOURCES:
            for node in ast.walk(tree(path)):
                if isinstance(node, ast.Import):
                    names = [a.name for a in node.names]
                elif isinstance(node, ast.ImportFrom):
                    names = [node.module or ""]
                    if node.module == "os":
                        for a in node.names:
                            self.assertNotRegex(a.name, banned_os, path.name)
                else:
                    names = []
                for name in names:
                    self.assertNotIn(name.split(".")[0], banned_modules, path.name)
                if (isinstance(node, ast.Attribute) and isinstance(node.value, ast.Name)
                        and node.value.id == "os"):
                    self.assertNotRegex(node.attr, banned_os, f"{path.name}:{node.lineno}")


if __name__ == "__main__":
    unittest.main()
