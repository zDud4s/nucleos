#!/usr/bin/env python3
"""Cover `claims_context` in `core/hooks/ask_daemon.py` (spec 2026-11-21-tickets-despacho-design, S5).

Tickets reach a session by assignment: the daemon sends only the session's own tickets (plus the one
`master-red` line), each already under its header. The hook must emit nothing when there are none,
emit the new header and the ticket context for an assigned ticket (never the old broadcast header),
and keep the digest to what it was sent, so a repeat is silent.

Imports the SOURCE, `core/hooks/ask_daemon.py`. Run: `python core/hooks/tests/test_claims_context.py`.
"""

import importlib.util
import os
import sys
import tempfile
from unittest import mock

os.environ["NUCLEOS_CLAIMS_OFF"] = "1"  # the exchange is faked below; nothing may reach a daemon

HOOK = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "ask_daemon.py"))
spec = importlib.util.spec_from_file_location("ask_daemon", HOOK)
hook = importlib.util.module_from_spec(spec)
spec.loader.exec_module(hook)

ASSIGNED = (
    "Ticket #7 is assigned to you (you hold it). Work it, or call `task_decline` with a reason. "
    "Do not mention it to other sessions.\nkey: test:a::b\nstatus: claimed\ndone: verify green"
)
OFFERED = (
    "Ticket #8 is offered to you: claim it or decline it with `task_decline` and a reason. "
    "Do not mention it to other sessions.\nkey: file:x.rs"
)
MASTER_RED = "Ticket #9: master is red; claim it only if your task hit it.\nkey: master-red"

failures = []


def check(name, ok, detail=""):
    if not ok:
        failures.append(f"{name}: {detail}")


def run(incidents, session, always_list=False):
    answer = {"registered": True, "notices": [], "incidents": incidents}
    with mock.patch.object(hook, "claims_exchange", return_value=answer):
        return hook.claims_context(
            {"session_id": session}, want_incidents=True, always_list=always_list
        )


def main():
    with tempfile.TemporaryDirectory() as tmp:
        os.environ[hook.CLAIMS_DIR_ENV] = tmp

        check("empty", run([], "sess-1") == "", "a session without tickets got text")

        text = run([ASSIGNED], "sess-2")
        check("assigned header", "is assigned to you" in text and "`task_decline`" in text, text)
        check("assigned context", "key: test:a::b" in text and "done: verify green" in text, text)
        check("no old header", "Live incidents in this project" not in text, text)
        check("no mention", "Do not mention it to other sessions." in text, text)

        check("repeat silent", run([ASSIGNED], "sess-2") == "", "unchanged list was emitted")
        check(
            "always_list",
            "is assigned to you" in run([ASSIGNED], "sess-2", always_list=True),
            "always_list did not re-emit",
        )

        both = run([OFFERED, MASTER_RED], "sess-3")
        check("offered header", "is offered to you: claim it or decline it" in both, both)
        check("master-red header", "master is red; claim it only if your task hit it" in both, both)

        check("went empty", run([], "sess-2") == "", "empty list emitted")
        check(
            "comes back",
            "is assigned to you" in run([ASSIGNED], "sess-2"),
            "returning ticket was silent",
        )

        bare = run(["conflict:a->b open"], "sess-4")
        check("bare line headed", bare.startswith(hook.TICKET_HEADERS["assigned"]), bare)


main()
if failures:
    print("FAIL")
    for line in failures:
        print(" -", line)
    sys.exit(1)
print("ok")
