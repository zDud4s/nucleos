#!/usr/bin/env python3
"""Cover `push_permission` in `core/hooks/ask_daemon.py`: the nucleos push command's allowance.

A push to origin master is allowed only with the marker env var AND the strict command shape; every
other push stays governed. Imports the SOURCE. Run: `python core/hooks/tests/test_push_permission.py`.
"""

import importlib.util
import io
import json
import os
from unittest import mock

os.environ["NUCLEOS_CLAIMS_OFF"] = "1"

HOOK = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "ask_daemon.py"))
spec = importlib.util.spec_from_file_location("ask_daemon", HOOK)
hook = importlib.util.module_from_spec(spec)
spec.loader.exec_module(hook)

SHA = "a" * 40
MARK = {hook.PUSH_ALLOW_ENV: f"{SHA}:master"}
failures = []


def check(name, ok, detail=""):
    if not ok:
        failures.append(f"{name}: {detail}")


def main():
    allowed = [
        f"git push origin {SHA}:master",
        f"git -C C:/repo push origin {SHA}:master",
        f"git -C /work/repo push origin {SHA}:master",
    ]
    for command in allowed:
        check("allowed " + command, hook.push_permission(command, MARK) is True)
    check("ref marker", hook.push_permission(
        "git push origin tree/x:master", {hook.PUSH_ALLOW_ENV: "tree/x:master"}))

    denied = [
        f"git push --force origin {SHA}:master",
        f"git push origin --force {SHA}:master",
        f"git push --force-with-lease origin {SHA}:master",
        f"git push origin +{SHA}:master",
        f"git push origin {SHA}:+master",
        f"git push origin :master",
        f"git push origin --delete master",
        f"git push --mirror origin",
        f"git push --all origin",
        f"git push origin {SHA}:main",
        f"git push origin {SHA}:master:other",
        f"git push upstream {SHA}:master",
        f"git push origin {SHA}:master && git push --force",
        f"git push origin {SHA}:master; rm x",
        f"git push origin {SHA}:master $(x)",
        f"git push origin {SHA}:master --force",
        f"git push origin {'b' * 40}:master",  # not the refspec the marker names
        f"git push origin HEAD..x:master",
        f"git push",
    ]
    for command in denied:
        check("denied " + command, hook.push_permission(command, MARK) is False)

    for env in ({}, {hook.PUSH_ALLOW_ENV: ""}, {hook.PUSH_ALLOW_ENV: SHA},
                {hook.PUSH_ALLOW_ENV: f"{SHA}:main"}):
        check("no marker " + repr(env), hook.push_permission(f"git push origin {SHA}:master", env) is False)
    # A marker typed inside the command is not the process environment.
    check("inline marker", hook.push_permission(
        f"NUCLEOS_PUSH_ALLOW={SHA}:master git push origin {SHA}:master", {}) is False)
    check("non-string", hook.push_permission(None, MARK) is False)

    # Through the hook: allowed with the marker, and still governed (daemon asked) without it.
    payload = {"hook_event_name": "PreToolUse", "tool_name": "Bash", "session_id": "s",
               "cwd": "/w", "tool_input": {"command": f"git push origin {SHA}:master"}}
    out = io.StringIO()
    with mock.patch.dict(os.environ, MARK), mock.patch("sys.stdout", out):
        try:
            hook.interactive_session(payload)
        except SystemExit:
            pass
    check("hook allows", '"permissionDecision": "allow"' in out.getvalue(), out.getvalue())

    asked = []
    out = io.StringIO()
    env = {k: v for k, v in os.environ.items() if k != hook.PUSH_ALLOW_ENV}
    with mock.patch.dict(os.environ, env, clear=True), mock.patch("sys.stdout", out), \
            mock.patch.object(hook, "control_token", side_effect=lambda cwd: asked.append(1) or "t"), \
            mock.patch.object(hook.urllib.request, "urlopen", side_effect=OSError("down")):
        try:
            hook.interactive_session(payload)
        except SystemExit:
            pass
    check("hook still governs", asked and '"permissionDecision": "allow"' not in out.getvalue(), out.getvalue())

    if failures:
        print("\n".join(failures))
        raise SystemExit(1)
    print("ok")


if __name__ == "__main__":
    main()
