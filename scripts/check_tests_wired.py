#!/usr/bin/env python3
"""Fail when a tracked test_*.py / test-*.py is run by no gate, or runs without asserting.

A gate runs a file when scripts/gates.sh names it (directly, through a `for` glob or through a
unittest discovery directory) or a `command:` of nucleos.tests.yaml names it. A file run as a plain
script must also run itself: defining test functions and calling none of them passes forever.

Usage:  python scripts/check_tests_wired.py [--root DIR]
"""

import argparse
import ast
import fnmatch
import re
import subprocess
import sys
from pathlib import Path, PurePosixPath

# Deliberately run by no gate. Every entry carries its reason; a stale entry fails the check.
EXCEPTIONS = {
    "scripts/test_tiers.py":
        "not a test: the test-tier tool gates.sh calls; its tests are tests/test_test_tiers.py",
    "scripts/metrics_tests/test_metrics_scripts.py":
        "no_test in nucleos.tests.yaml: hand-run measurement scripts",
    "scripts/metrics_tests/test_context_fit_measure.py":
        "no_test in nucleos.tests.yaml: hand-run measurement script",
    "scripts/test-check-landing-branch-literal.py":
        "ticket #1260: its real-tree pass is red on hard-coded `master` literals; wire it when fixed",
}

FOR_GLOB = re.compile(r"\bfor\s+\w+\s+in\s+(\S+\*\S*?)\s*;\s*do\b")
DISCOVERY = re.compile(r"(?:-m unittest discover|run_bounded\.py)\s+-s\s+(\S+)\s+-p\s+'([^']+)'")
CASE_PYTEST = re.compile(r"^\s*([\w.*|-]+)\).*-m pytest\b")


def is_test_file(path):
    return fnmatch.fnmatchcase(PurePosixPath(path).name, "test[_-]*.py")


def command_lines(root):
    """(gates.sh code lines, nucleos.tests.yaml `command:` values)."""
    gates = (root / "scripts" / "gates.sh").read_text(encoding="utf-8")
    code = [l for l in gates.splitlines() if not l.lstrip().startswith("#")]
    yaml = root / "nucleos.tests.yaml"
    text = yaml.read_text(encoding="utf-8") if yaml.is_file() else ""
    return code, re.findall(r"^\s*command:\s*(.+)$", text, re.M)


def runners(path, code, yaml_commands):
    """How the gates run `path`: a set of "script", "pytest" and "discovery"."""
    found = set()
    named = re.compile(r"(?<![\w./-])" + re.escape(path) + r"(?![\w./-])")
    for line in code + yaml_commands:
        if named.search(line):
            found.add("pytest" if "pytest" in line else "script")
        for directory, pattern in DISCOVERY.findall(line):
            p = PurePosixPath(path)
            if str(p.parent) == directory and fnmatch.fnmatchcase(p.name, pattern):
                found.add("discovery")
    pytest_names = [n for l in code for m in CASE_PYTEST.finditer(l) for n in m.group(1).split("|")]
    for line in code:
        for glob in FOR_GLOB.findall(line):
            p, g = PurePosixPath(path), PurePosixPath(glob)
            if p.parent == g.parent and fnmatch.fnmatchcase(p.name, g.name):
                found.add("pytest" if p.name in pytest_names else "script")
    return found


def runs_itself(source):
    """True when executing `source` as a script reaches its tests.

    That is a `__main__` guard, or module-level code that asserts, exits, or calls something the
    file itself defines.
    """
    tree = ast.parse(source)
    defs = (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)
    own = {n.name for n in tree.body if isinstance(n, defs)}
    for stmt in tree.body:
        if isinstance(stmt, defs):
            continue
        for node in ast.walk(stmt):
            if isinstance(node, ast.Assert):
                return True
            if isinstance(node, ast.Name) and node.id == "__name__":
                return True
            if isinstance(node, ast.Call):
                f = node.func
                if isinstance(f, ast.Name) and f.id in own:
                    return True
                if isinstance(f, ast.Attribute) and f.attr == "exit":
                    return True
    return False


def problems(root, tracked, exceptions=EXCEPTIONS):
    code, yaml_commands = command_lines(root)
    out = []
    tests = sorted(p for p in tracked if is_test_file(p) and (root / p).is_file())
    for path in tests:
        how = runners(path, code, yaml_commands)
        if path in exceptions:
            if how:
                out.append(f"{path}: listed as an exception but a gate runs it; drop the entry")
        elif not how:
            out.append(f"{path}: no gate runs it (wire it in scripts/gates.sh or nucleos.tests.yaml)")
        elif how == {"script"}:
            if not runs_itself((root / path).read_text(encoding="utf-8")):
                out.append(f"{path}: run as a script but calls none of its tests; use pytest")
    for path in sorted(exceptions):
        if path not in tests:
            out.append(f"{path}: exception for a file that is not tracked; drop the entry")
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--root", default=str(Path(__file__).resolve().parent.parent))
    root = Path(ap.parse_args().root)
    listing = subprocess.run(["git", "ls-files", "-z"], cwd=root, capture_output=True, check=True)
    found = problems(root, listing.stdout.decode("utf-8").split("\0"))
    if found:
        print("\n".join(found))
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
