#!/usr/bin/env python3
"""Cover the engine-neutral routes `ask_daemon.py` talks to for a run (agnostic execution, C1.4).

A run's tool gate goes to `/hooks/node-gate` and its outcome report to `/hooks/node-gate-post`,
both tagged `engine: "claude"`. Imports the SOURCE. Run: `python -m pytest core/hooks/tests -q`.
"""

import importlib.util
import json
import os
from unittest import mock

import pytest

os.environ["NUCLEOS_CLAIMS_OFF"] = "1"

HOOK = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "ask_daemon.py"))
spec = importlib.util.spec_from_file_location("ask_daemon", HOOK)
hook = importlib.util.module_from_spec(spec)
spec.loader.exec_module(hook)


@pytest.fixture(autouse=True)
def run_env(monkeypatch):
    monkeypatch.setenv("NUCLEOS_RUN_ID", "42")
    monkeypatch.setenv("NUCLEOS_DAEMON_URL", "http://127.0.0.1:9")
    monkeypatch.setenv("NUCLEOS_DAEMON_TOKEN", "tok")


def run_gate(payload):
    """Runs `main()` for a PreToolUse call; returns the request the gate sent."""
    sent = []

    def fake_open(request, timeout):
        sent.append(request)
        return {"decision": "allow", "reason": "ok"}

    with mock.patch.object(hook, "read_stdin_once", return_value=(payload, None)), \
         mock.patch.object(hook, "open_json_retrying_unavailable", side_effect=fake_open), \
         mock.patch.object(hook, "admit_heavy"), \
         mock.patch.object(hook, "claimed_land_override", return_value=False):
        with pytest.raises(SystemExit):
            hook.main()
    assert len(sent) == 1
    return sent[0]


def test_run_branch_posts_to_node_gate_with_engine_claude():
    request = run_gate(
        {
            "hook_event_name": "PreToolUse",
            "tool_name": "Bash",
            "tool_input": {"command": "ls"},
            "cwd": "C:/work",
            "session_id": "sess-1",
        }
    )
    assert request.full_url.endswith("/hooks/node-gate")
    body = json.loads(request.data)
    assert body["engine"] == "claude"
    assert body["run_id"] == 42
    assert body["cwd"] == "C:/work"
    assert body["session_id"] == "sess-1"
    assert body["tool_name"] == "Bash"


def test_post_event_posts_to_node_gate_post():
    sent = []

    class Ctx:
        def __enter__(self):
            return self

        def __exit__(self, *args):
            return False

    def fake_urlopen(request, timeout):
        sent.append(request)
        return Ctx()

    with mock.patch.object(hook.urllib.request, "urlopen", side_effect=fake_urlopen):
        hook.report_outcome(
            {
                "hook_event_name": "PostToolUse",
                "tool_name": "Read",
                "tool_input": {"file_path": "a"},
                "tool_response": {"ok": True},
                "tool_use_id": "tu-1",
                "cwd": "C:/work",
                "session_id": "sess-1",
            }
        )
    assert len(sent) == 1
    assert sent[0].full_url.endswith("/hooks/node-gate-post")
    body = json.loads(sent[0].data)
    assert body["engine"] == "claude"
    assert body["event"] == "PostToolUse"
    assert body["tool_use_id"] == "tu-1"
    assert body["tool_response"] == {"ok": True}
    assert body["cwd"] == "C:/work"
    assert body["session_id"] == "sess-1"


def test_agent_fields_still_ride_along():
    request = run_gate(
        {
            "hook_event_name": "PreToolUse",
            "tool_name": "Bash",
            "tool_input": {"command": "ls"},
            "agent_id": "ag-1",
            "agent_type": "coder",
        }
    )
    body = json.loads(request.data)
    assert body["agent_id"] == "ag-1"
    assert body["agent_type"] == "coder"
    assert body["engine"] == "claude"
