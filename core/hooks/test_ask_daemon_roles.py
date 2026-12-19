#!/usr/bin/env python3
"""D10 on a governed run: who is calling reaches the daemon, and `node_open` is stamped.

Run: `python core/hooks/test_ask_daemon_roles.py`.

The payloads are fixtures in the shape of a subagent's PreToolUse input. They show what the hook
does with `agent_id`/`agent_type`, not that a given Claude Code version sends them.
"""
import importlib.util
import io
import json
import os
import unittest
from unittest import mock

HOOK = os.path.join(os.path.dirname(os.path.abspath(__file__)), "ask_daemon.py")
spec = importlib.util.spec_from_file_location("ask_daemon", HOOK)
hook = importlib.util.module_from_spec(spec)
spec.loader.exec_module(hook)


class _Reply:
    def __init__(self, body):
        self._body = json.dumps(body).encode()

    def __enter__(self):
        return self

    def __exit__(self, *_exc):
        return False

    def read(self):
        return self._body


def node_open_payload(tool_input, **who):
    return {
        "hook_event_name": "PreToolUse",
        "session_id": "roles",
        "cwd": "/work/repo",
        "tool_name": hook.NODE_OPEN_TOOL,
        "tool_input": tool_input,
        **who,
    }


def run_gate(payload, answer):
    """`main()` as a governed run: returns `(request bodies, printed hook output)`."""
    bodies = []

    def urlopen(request, timeout=None):
        bodies.append(json.loads(request.data))
        return _Reply(answer)

    env = {
        "NUCLEOS_RUN_ID": "7",
        "NUCLEOS_DAEMON_URL": "http://127.0.0.1:1",
        "NUCLEOS_DAEMON_TOKEN": "tok",
    }
    printed = io.StringIO()
    with mock.patch.dict(os.environ, env):
        with mock.patch("sys.stdin", io.StringIO(json.dumps(payload))):
            with mock.patch.object(hook.urllib.request, "urlopen", side_effect=urlopen):
                with mock.patch("sys.stdout", printed):
                    try:
                        hook.main()
                    except SystemExit:
                        pass
    return bodies, json.loads(printed.getvalue())


def updated_input(output):
    return output["hookSpecificOutput"].get("updatedInput")


ALLOW = {"decision": "allow", "reason": "ok"}


class RunPathIdentity(unittest.TestCase):
    def test_agent_type_in_the_hook_input_reaches_the_run_decision(self):
        payload = node_open_payload({"title": "t"}, agent_id="a1", agent_type="wf-leaf")
        bodies, _ = run_gate(payload, ALLOW)
        self.assertEqual(bodies[0]["agent_id"], "a1")
        self.assertEqual(bodies[0]["agent_type"], "wf-leaf")

    def test_a_runs_node_open_carries_the_callers_id_over_a_forged_one(self):
        payload = node_open_payload({"title": "t", "agent_id": "forged"}, agent_id="a1")
        _, output = run_gate(payload, ALLOW)
        self.assertEqual(updated_input(output), {"title": "t", "agent_id": "a1"})

    def test_a_runs_node_open_loses_a_forged_id_when_the_caller_has_none(self):
        payload = node_open_payload({"title": "t", "agent_id": "forged"})
        _, output = run_gate(payload, ALLOW)
        self.assertEqual(updated_input(output), {"title": "t"})

    def test_the_stamp_goes_on_top_of_the_daemons_rewrite(self):
        payload = node_open_payload({"title": "t"}, agent_id="a1")
        _, output = run_gate(payload, {**ALLOW, "updated_input": {"title": "rewritten"}})
        self.assertEqual(updated_input(output), {"title": "rewritten", "agent_id": "a1"})

    def test_a_runs_node_open_with_nothing_to_change_is_not_rewritten(self):
        _, output = run_gate(node_open_payload({"title": "t"}), ALLOW)
        self.assertIsNone(updated_input(output))

    def test_a_refused_node_open_stays_refused(self):
        payload = node_open_payload({"title": "t"}, agent_id="a1")
        _, output = run_gate(payload, {"decision": "deny", "reason": "no"})
        self.assertEqual(output, {"decision": "block", "reason": "no"})


class AgentTypeProbe(unittest.TestCase):
    """D10 probe: `NUCLEOS_HOOK_PROBE` lists the keys of each PreToolUse input, so a run of a real
    Claude Code version shows whether `agent_type` reaches the hook. This pins the probe itself."""

    def probed_keys(self, payload):
        import tempfile

        with tempfile.TemporaryDirectory() as folder:
            path = os.path.join(folder, "probe.jsonl")
            with mock.patch.dict(os.environ, {hook.HOOK_PROBE_ENV: path}):
                hook._conductor_probe(payload)
            with open(path, encoding="utf-8") as handle:
                return json.loads(handle.readline())

    def test_the_probe_lists_agent_type_when_the_input_carries_it(self):
        payload = node_open_payload({"title": "t"}, agent_id="a1", agent_type="wf-leaf")
        keys = self.probed_keys(payload)
        self.assertIn("agent_type", keys)
        self.assertIn("agent_id", keys)

    def test_the_probe_shows_a_top_level_call_without_either_key(self):
        keys = self.probed_keys(node_open_payload({"title": "t"}))
        self.assertNotIn("agent_type", keys)
        self.assertNotIn("agent_id", keys)


if __name__ == "__main__":
    unittest.main()
