"""Spec 2026-12-06 broker-espera-agnostica 3.1: the hook never emits `--wait-max`.

Subagent heavy calls are rewritten to run in the background instead; the foreground
tool timeout no longer applies, so the broker may wait without a limit.
"""
import importlib.util
import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
CORE_COPY = ROOT / "core" / "hooks" / "ask_daemon.py"
CLAUDE_COPY = ROOT / ".claude" / "hooks" / "ask_daemon.py"
GUARD = ROOT / "scripts" / "heavy_guard.py"


def _load_guard():
    sys.path.insert(0, str(GUARD.parent))
    try:
        spec = importlib.util.spec_from_file_location("heavy_guard_nowaitmax", GUARD)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        return mod
    finally:
        sys.path.pop(0)


class NoWaitMaxTest(unittest.TestCase):
    def test_hook_copies_are_byte_identical(self):
        self.assertEqual(CORE_COPY.read_bytes(), CLAUDE_COPY.read_bytes())

    def test_hook_source_never_builds_a_wait_max_flag(self):
        text = CORE_COPY.read_text(encoding="utf-8")
        for line in text.splitlines():
            if "--wait-max" in line:
                # The only accepted mention: the conductor's list of value flags it tolerates.
                self.assertIn("CONDUCTOR_HEAVY_VALUE_FLAGS", line)

    def test_subagent_rewrite_has_no_wait_max_and_runs_in_background(self):
        guard = _load_guard()
        payload = {
            "tool_name": "Bash",
            "agent_id": "a1",
            "cwd": str(ROOT),
            "tool_input": {"command": "go test -run TestX ./...", "timeout": 600000},
        }
        out = guard.decide(payload, str(ROOT), True, sys.executable)
        self.assertIsNotNone(out, "a filtered go test must be rewritten")
        updated = out["hookSpecificOutput"].get("updatedInput", {})
        self.assertNotIn("--wait-max", updated.get("command", ""))
        self.assertIs(updated.get("run_in_background"), True)

    def test_owner_rewrite_stays_foreground(self):
        guard = _load_guard()
        payload = {
            "tool_name": "Bash",
            "cwd": str(ROOT),
            "tool_input": {"command": "go test -run TestX ./..."},
        }
        out = guard.decide(payload, str(ROOT), True, sys.executable)
        self.assertIsNotNone(out, "a filtered go test must be rewritten")
        updated = out["hookSpecificOutput"].get("updatedInput", {})
        self.assertNotIn("--wait-max", updated.get("command", ""))
        self.assertNotIn("run_in_background", updated)


if __name__ == "__main__":
    unittest.main()
