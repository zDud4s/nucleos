"""SessionStart: asks the daemon what this project's recent rework was and adds it as context.

Its own script and not ask_daemon.py, so a failure here cannot touch the gate. The project is opted
in on the daemon's side; for any other the answer is empty and nothing is printed. It never exits
with anything but 0.
"""

import json
import os
import sys
import time
import urllib.request

# The whole run, below the entry's configured timeout (devtime_session.rs); token discovery may
# take at most TOKEN_SECONDS of it and the request gets whatever is left.
BUDGET_SECONDS = 16
TOKEN_SECONDS = 8


def main():
    deadline = time.monotonic() + BUDGET_SECONDS
    # ask_daemon.py is one directory up in the unit config dir.
    sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
    sys.dont_write_bytecode = True
    import ask_daemon

    # A launched run or an app chat has its own key and gets the summary in its prompt.
    if ask_daemon.run_token():
        return
    payload = json.loads(sys.stdin.buffer.read() or b"{}")
    cwd = payload.get("cwd") or os.getcwd()
    token, _why = ask_daemon.read_control_token(cwd, total_timeout=TOKEN_SECONDS, from_files=True)
    if not token:
        return
    daemon_url = os.environ.get("NUCLEOS_DAEMON_URL") or ask_daemon.DEFAULT_DAEMON_URL
    request = urllib.request.Request(
        f"{daemon_url}/hooks/devtime-session",
        data=json.dumps({"cwd": cwd}).encode(),
        headers={"Authorization": f"Bearer {token}", "Content-Type": "application/json"},
    )
    left = max(0.05, deadline - time.monotonic())
    with urllib.request.urlopen(request, timeout=left) as response:
        text = json.load(response).get("text")
    if text:
        ask_daemon.tell(text, "SessionStart")


if __name__ == "__main__":
    try:
        main()
    except Exception:
        pass
    sys.exit(0)
