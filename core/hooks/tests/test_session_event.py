"""UserPromptSubmit and SessionStart: one request, one budget, and a marker for a hook that died.

Run with `python core/hooks/tests/<this file>`. No daemon and no network.
"""

import importlib.util
import io
import json
import os
import sys
import tempfile
import time
import types
import urllib.error
from pathlib import Path

HOOKS = Path(__file__).resolve().parent.parent
failures = []


def check(condition, message):
    if not condition:
        failures.append(message)


def load(name):
    spec = importlib.util.spec_from_file_location(name, HOOKS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class Reply:
    status = 200

    def __init__(self, body):
        self.body = json.dumps(body).encode()

    def read(self, *args):
        return self.body

    def __enter__(self):
        return self

    def __exit__(self, *args):
        return False


class Outcome:
    def __init__(self):
        self.code = None
        self.out = ""
        self.err = ""
        self.requests = []
        self.markers = []
        self.claims_state = None


def run(tmp, answer, event="UserPromptSubmit", in_run=False, budget=None, delay=0.0,
        leftovers=()):
    """One `main()` of a fresh module. `answer` is the daemon's body, or an exception to raise."""
    ask = load("ask_daemon")
    markers = os.path.join(tmp, "markers")
    claims = os.path.join(tmp, "claims.json")
    os.makedirs(markers, exist_ok=True)
    for name, entry in leftovers:
        with open(os.path.join(markers, name), "w", encoding="utf-8") as handle:
            json.dump(entry, handle)

    payload = {"hook_event_name": event, "session_id": "s1", "cwd": tmp, "prompt": "hello"}
    outcome = Outcome()

    def urlopen(request, timeout=None):
        outcome.requests.append((request.full_url, json.loads(request.data), timeout))
        time.sleep(delay)
        if isinstance(answer, BaseException):
            raise answer
        return Reply(answer)

    ask.read_stdin_once = lambda: (payload, None)
    ask.read_control_token = lambda *args, **kwargs: ("token", None)
    ask.claims_off = lambda: False
    ask.claims_state_path = lambda session_id: claims
    ask.conductor_context = lambda payload: ""
    ask.conductor_prompt_reminder = lambda payload: "LOCAL HINT"
    ask.conductor_prompt = lambda payload, state: None
    ask.conductor_state = lambda payload: {}
    ask.conductor_registration = lambda payload, state=None: (
        None if in_run else {"session_id": "s1", "project": "p"}
    )
    if budget is not None:
        ask.HOOK_BUDGET_SECONDS[event] = budget
        ask.HOOK_BUDGET_SECONDS["UserPromptSubmit"] = budget
        ask.DEADLINE_MARGIN_SECONDS = 0

    saved_env = dict(os.environ)
    saved_streams = sys.stdout, sys.stderr
    saved_urlopen = ask.urllib.request.urlopen
    out = io.TextIOWrapper(io.BytesIO(), encoding="utf-8")
    err = io.TextIOWrapper(io.BytesIO(), encoding="utf-8")
    try:
        os.environ["NUCLEOS_HOOK_MARKERS_DIR"] = markers
        os.environ.pop("NUCLEOS_RUN_ID", None)
        if in_run:
            os.environ["NUCLEOS_RUN_ID"] = "7"
        ask.urllib.request.urlopen = urlopen
        sys.stdout, sys.stderr = out, err
        try:
            ask.main()
        except SystemExit as stop:
            outcome.code = stop.code
    finally:
        ask.urllib.request.urlopen = saved_urlopen
        sys.stdout, sys.stderr = saved_streams
        os.environ.clear()
        os.environ.update(saved_env)
    out.flush()
    err.flush()
    outcome.out = out.buffer.getvalue().decode("utf-8")
    outcome.err = err.buffer.getvalue().decode("utf-8")
    outcome.markers = sorted(os.listdir(markers))
    if os.path.exists(claims):
        with open(claims, encoding="utf-8") as handle:
            outcome.claims_state = json.load(handle)
    return outcome


def answer(bundle=(), claims=None, others=None):
    return {"claims": claims, "others": others, "bundle": list(bundle)}


def old(event, session_id, age):
    return {"event": event, "session_id": session_id, "started_at": int(time.time()) - age}


def not_found():
    return urllib.error.HTTPError("http://daemon/hooks/session-event", 404, "no", {}, None)


def test_one_request():
    for event in ("UserPromptSubmit", "SessionStart"):
        with tempfile.TemporaryDirectory() as tmp:
            got = run(tmp, answer([{"exit_code": 0, "stdout": "FROM BUNDLE", "stderr": ""}],
                                  others=["other"]), event=event)
        check(len(got.requests) == 1, f"{event}: {len(got.requests)} requests")
        if not got.requests:
            continue
        url, body, timeout = got.requests[0]
        check(url.endswith("/hooks/session-event"), url)
        check(set(body) == {"payload", "deadline_ms", "want_claims", "want_incidents",
                            "conductor", "unfinished"}, f"body keys {sorted(body)}")
        check(body["payload"]["hook_event_name"] == event, "payload not sent as read")
        check(body["want_claims"] is True and body["want_incidents"] is True, "claims not wanted")
        check(0 < body["deadline_ms"] <= 20_000, f"deadline_ms {body['deadline_ms']}")
        check(0 < timeout <= 22, f"request timeout {timeout}")
        check(got.code == 0, f"{event}: exit {got.code}")
        for wanted in ("FROM BUNDLE", "LOCAL HINT", "parallel"):
            check(wanted in got.out, f"{event}: {wanted!r} missing from {got.out!r}")
        check(got.claims_state is None, "claims null must not write claims state")
        check(got.markers == [], f"{event}: marker left {got.markers}")


def test_run_sends_nothing():
    with tempfile.TemporaryDirectory() as tmp:
        got = run(tmp, answer(), in_run=True)
    check(got.requests == [], "a run's key does not open the route")
    check(got.code == 0 and got.out == "", f"run: {got.code} {got.out!r}")
    check(got.markers == [], f"run: marker left {got.markers}")


def test_fails_open():
    for error in (not_found(), urllib.error.URLError("down"), TimeoutError()):
        with tempfile.TemporaryDirectory() as tmp:
            got = run(tmp, error)
        check(got.code == 0, f"{error!r}: exit {got.code}")
        check(got.out.strip() == "LOCAL HINT", f"{error!r}: {got.out!r}")
        if isinstance(error, urllib.error.HTTPError):
            check(got.claims_state is None, "404 must change no state")


def test_bundle_block():
    with tempfile.TemporaryDirectory() as tmp:
        got = run(tmp, answer([{"exit_code": 2, "stdout": "", "stderr": "blocked by bundle"}]))
    check(got.code == 2, f"exit {got.code}")
    check("blocked by bundle" in got.err, f"stderr {got.err!r}")
    check(got.markers == [], "a hook that answered leaves no marker")


def test_leftovers_are_reported_then_removed():
    leftovers = [
        ("a.json", old("UserPromptSubmit", "s1", 1)),
        ("b.json", old("SessionStart", "s2", 3600)),
        ("c.json", old("UserPromptSubmit", "s3", 0)),
    ]
    with tempfile.TemporaryDirectory() as tmp:
        got = run(tmp, answer(), leftovers=leftovers)
    sent = got.requests[0][1]["unfinished"] if got.requests else []
    check([e["session_id"] for e in sent] == ["s1", "s2"], f"unfinished {sent}")
    check(all(set(e) == {"event", "session_id", "started_at"} for e in sent), f"shape {sent}")
    check(all(isinstance(e["started_at"], str) for e in sent), f"started_at not text {sent}")
    check(got.markers == ["c.json"], f"after report: {got.markers}")

    for error in (not_found(), urllib.error.URLError("down")):
        with tempfile.TemporaryDirectory() as tmp:
            got = run(tmp, error, leftovers=leftovers[:1])
        check(got.markers == ["a.json"], f"{error!r}: unreported marker removed: {got.markers}")


def test_over_budget_leaves_a_marker():
    with tempfile.TemporaryDirectory() as tmp:
        got = run(tmp, TimeoutError(), budget=0.5, delay=0.6)
    check(got.code == 0, f"exit {got.code}")
    check(len(got.markers) == 1, f"markers {got.markers}")


def test_main_root_from_files():
    ask = load("ask_daemon")
    with tempfile.TemporaryDirectory() as tmp:
        root = os.path.realpath(tmp)
        main_repo = os.path.join(root, "main")
        git_dir = os.path.join(main_repo, ".git", "worktrees", "wt")
        linked = os.path.join(root, "linked")
        os.makedirs(git_dir)
        os.makedirs(os.path.join(linked, "sub"))
        with open(os.path.join(git_dir, "commondir"), "w", encoding="utf-8") as handle:
            handle.write("../..\n")
        with open(os.path.join(linked, ".git"), "w", encoding="utf-8") as handle:
            handle.write(f"gitdir: {git_dir}\n")
        for start in (main_repo, os.path.join(linked, "sub")):
            found = ask.main_root_from_files(start)
            check(found is not None and os.path.samefile(found, main_repo),
                  f"{start}: {found}")


def test_devtime_stays_inside_its_budget():
    devtime = load("devtime_session")
    seen = {}

    def read_control_token(cwd, **kwargs):
        seen["token"] = kwargs.get("total_timeout")
        return "token", None

    def urlopen(request, timeout=None):
        seen["request"] = timeout
        return Reply({"text": ""})

    fake = types.SimpleNamespace(
        run_token=lambda: None, read_control_token=read_control_token,
        DEFAULT_DAEMON_URL="http://daemon", tell=lambda *args: None,
    )
    saved_module = sys.modules.get("ask_daemon")
    saved_stdin, saved_path = sys.stdin, list(sys.path)
    saved_urlopen = devtime.urllib.request.urlopen
    try:
        sys.modules["ask_daemon"] = fake
        sys.stdin = io.TextIOWrapper(io.BytesIO(b"{}"))
        devtime.urllib.request.urlopen = urlopen
        devtime.main()
    finally:
        devtime.urllib.request.urlopen = saved_urlopen
        sys.stdin, sys.path[:] = saved_stdin, saved_path
        if saved_module is None:
            sys.modules.pop("ask_daemon", None)
        else:
            sys.modules["ask_daemon"] = saved_module
    check(seen.get("token") == devtime.TOKEN_SECONDS, f"token timeout {seen.get('token')}")
    check(0 < seen.get("request", 0) <= devtime.BUDGET_SECONDS, f"request {seen.get('request')}")


if __name__ == "__main__":
    sys.dont_write_bytecode = True
    for name, test in list(globals().items()):
        if name.startswith("test_") and callable(test):
            test()
    for failure in failures:
        print(f"FAIL: {failure}")
    print("ok" if not failures else f"{len(failures)} failure(s)")
    sys.exit(1 if failures else 0)
