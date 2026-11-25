#!/usr/bin/env python3
"""Cover the generated-context-file refusal of `core/hooks/ask_daemon.py` (an interactive session).

Imports the SOURCE `core/hooks/ask_daemon.py`, like `scripts/test-agent-model-hook.py`.

Run:  python scripts/test-generated-context-hook.py
"""

import importlib.util
import json
import os
import sys
import tempfile

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), ".."))
spec = importlib.util.spec_from_file_location("ask_daemon", os.path.join(ROOT, "core", "hooks", "ask_daemon.py"))
hook = importlib.util.module_from_spec(spec)
spec.loader.exec_module(hook)


def project():
    base = tempfile.mkdtemp()
    repo, state = os.path.join(base, "repo"), os.path.join(base, "state")
    os.makedirs(os.path.join(repo, ".nucleos", "workflow"))
    os.makedirs(state)
    with open(os.path.join(repo, ".nucleos", "workflow", "project.json"), "w", encoding="utf-8") as out:
        json.dump({"state_dir": state}, out)
    return repo, state


def refusal(tool, repo, path):
    return hook.generated_context_refusal({"tool_name": tool, "cwd": repo, "tool_input": {"file_path": path}})


def main():
    repo, state = project()
    for name in ("memory.md", "decisions.md", "memory-archive.md"):
        for tool in ("Write", "Edit", "MultiEdit"):
            got = refusal(tool, repo, os.path.join(state, name))
            assert got and "memory_append" in got and "supersedes" in got, (tool, name, got)
    # Reads, other files and other directories are no business of this rule.
    assert refusal("Read", repo, os.path.join(state, "memory.md")) is None
    assert refusal("Write", repo, os.path.join(state, "notes.md")) is None
    assert refusal("Write", repo, os.path.join(state, "notes", "memory.md")) is None
    assert refusal("Write", repo, os.path.join(repo, "memory.md")) is None
    # A project with no workflow pointer has no state dir, so nothing to guard.
    assert refusal("Write", tempfile.mkdtemp(), "memory.md") is None
    print("ok")


if __name__ == "__main__":
    sys.exit(main())
