#!/usr/bin/env python3
"""scripts/decision_watch.py against a fake local daemon (spec 2026-12-14, sections 3.5, 3.6, 5).

The script runs as a subprocess, as a Monitor would run it; the fake server records every request
and answers from a script, so resume-by-seq, the filters and the token's absence from the output are
checked on the wire.
"""

import json
import os
import subprocess
import sys
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlparse

SCRIPT = Path(__file__).resolve().parents[1] / "decision_watch.py"
TOKEN = "s3cr3t-token-value-0123456789"


def ev(seq, kind="gate_red", owner=True):
    return {"seq": seq, "event": "decision.created", "decision_id": f"d-{seq}", "kind": kind,
            "owner_bound": owner}


class Fake:
    """Serves only `/decisions/events` (anything else is a 404); `respond(fake, handler, query)` decides each answer."""

    def __init__(self, respond):
        self.requests = []  # (query dict, headers dict)
        self.respond = respond
        fake = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def do_GET(self):
                query = parse_qs(urlparse(self.path).query)
                fake.requests.append((query, dict(self.headers)))
                if urlparse(self.path).path != "/decisions/events":
                    self.send_response(404)
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                if self.headers.get("Authorization") != f"Bearer {TOKEN}":
                    self.send_response(401)
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                if len(query.get("kind", [])) > 1:  # the daemon refuses a repeated field
                    json_reply(self, {"error": "duplicate field `kind`"}, 400)
                    return
                fake.respond(fake, self, query)

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.server.server_address[1]
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()


def json_reply(handler, body, code=200):
    raw = json.dumps(body).encode()
    handler.send_response(code)
    handler.send_header("Content-Type", "application/json")
    handler.send_header("Content-Length", str(len(raw)))
    handler.end_headers()
    handler.wfile.write(raw)


def sse_reply(handler, events, ping=True):
    handler.send_response(200)
    handler.send_header("Content-Type", "text/event-stream")
    handler.send_header("Connection", "close")
    handler.end_headers()
    if ping:
        handler.wfile.write(b": ping\n\n")
    for e in events:
        handler.wfile.write(f"id: {e['seq']}\ndata: {json.dumps(e)}\n\n".encode())
    handler.wfile.flush()
    handler.close_connection = True


def run_script(fake, *args, token=TOKEN, timeout=30, extra_env=None):
    env = dict(os.environ, NUCLEOS_TOKEN=token, NUCLEOS_PORT=str(fake.port), **(extra_env or {}))
    return subprocess.run([sys.executable, str(SCRIPT), *args], env=env, capture_output=True,
                          text=True, timeout=timeout)


def stream_script(fake, want_lines, *args, timeout=30):
    """Starts the script, collects stdout until `want_lines` lines arrived, then stops it."""
    env = dict(os.environ, NUCLEOS_TOKEN=TOKEN, NUCLEOS_PORT=str(fake.port))
    proc = subprocess.Popen([sys.executable, str(SCRIPT), *args], env=env, text=True,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    lines = []
    timer = threading.Timer(timeout, proc.kill)
    timer.start()
    try:
        while len(lines) < want_lines:
            line = proc.stdout.readline()
            if not line:
                break
            lines.append(line)
    finally:
        timer.cancel()
        proc.kill()
        err = proc.stderr.read()
        proc.stdout.close()
        proc.stderr.close()
        proc.wait()
    return lines, err


class LongPoll(unittest.TestCase):
    def test_once_prints_one_json_line_per_event_and_hides_token(self):
        events = [ev(1), ev(2, "ask_owner", False)]
        fake = Fake(lambda f, h, q: json_reply(h, {"events": events, "last_seq": 2}))
        self.addCleanup(fake.close)
        out = run_script(fake, "--once", "--since", "0", "--verbose")
        self.assertEqual(out.returncode, 0, out.stderr)
        lines = out.stdout.splitlines()
        self.assertEqual([json.loads(line) for line in lines], events)
        self.assertNotIn(TOKEN, out.stdout)
        self.assertNotIn(TOKEN, out.stderr)
        query, headers = fake.requests[0]
        self.assertEqual(query["since"], ["0"])
        self.assertEqual(headers["Authorization"], f"Bearer {TOKEN}")

    def test_filters_go_to_the_server(self):
        def respond(f, h, q):
            if len(f.requests) == 1:
                json_reply(h, {"events": [], "last_seq": 7})
            else:
                json_reply(h, {"events": [ev(8)], "last_seq": 8})

        fake = Fake(respond)
        self.addCleanup(fake.close)
        out = run_script(fake, "--once", "--owner-only", "--kind", "gate_red", "--kind",
                         "ask_owner")
        self.assertEqual(out.returncode, 0, out.stderr)
        # --once waits for the first batch of events, not for the first (empty) answer
        self.assertEqual([json.loads(line)["seq"] for line in out.stdout.splitlines()], [8])
        query, _ = fake.requests[0]
        self.assertEqual(query["owner_only"], ["true"])
        self.assertEqual(query["kind"], ["gate_red,ask_owner"])
        self.assertNotIn("since", query)  # omitted: only new events
        self.assertEqual(query["wait"], ["0"])
        self.assertEqual(fake.requests[1][0]["since"], ["7"])

    def test_non_latin_text_survives_a_narrow_console_encoding(self):
        event = dict(ev(1), question="decisão → \U0001F680")
        fake = Fake(lambda f, h, q: json_reply(h, {"events": [event], "last_seq": 1}))
        self.addCleanup(fake.close)
        out = run_script(fake, "--once", "--since", "0", extra_env={"PYTHONIOENCODING": "cp1252"})
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertEqual(json.loads(out.stdout), event)

    def test_drop_before_first_event_keeps_the_start_position(self):
        def respond(f, h, q):
            n = len(f.requests)
            if n == 1:
                json_reply(h, {"events": [], "last_seq": 7})
            elif n == 2:
                json_reply(h, {"error": "boom"}, 500)
            else:
                json_reply(h, {"events": [ev(8)], "last_seq": 8})

        fake = Fake(respond)
        self.addCleanup(fake.close)
        lines, err = stream_script(fake, 1, "--long-poll")
        self.assertEqual([json.loads(line)["seq"] for line in lines], [8], err)
        self.assertEqual([q.get("since") for q, _ in fake.requests[:3]], [None, ["7"], ["7"]])

    def test_resumes_from_last_seq_after_an_error_without_duplicates(self):
        def respond(f, h, q):
            n = len(f.requests)
            if n == 1:
                json_reply(h, {"events": [ev(1), ev(2)], "last_seq": 2})
            elif n == 2:
                json_reply(h, {"error": "boom"}, 500)  # a drop
            elif n == 3:  # a server that repeats seq 2: the script must not print it again
                json_reply(h, {"events": [ev(2), ev(3)], "last_seq": 3})
            else:
                json_reply(h, {"events": [ev(4)], "last_seq": 4})

        fake = Fake(respond)
        self.addCleanup(fake.close)
        lines, err = stream_script(fake, 4, "--long-poll", "--since", "0")
        self.assertEqual([json.loads(line)["seq"] for line in lines], [1, 2, 3, 4], err)
        since = [q.get("since") for q, _ in fake.requests[:4]]
        self.assertEqual(since, [["0"], ["2"], ["2"], ["3"]])
        self.assertNotIn(TOKEN, err)

    def test_last_seq_advances_with_no_events(self):
        def respond(f, h, q):
            if len(f.requests) == 1:
                json_reply(h, {"events": [], "last_seq": 9})  # all filtered out
            else:
                json_reply(h, {"events": [ev(10)], "last_seq": 10})

        fake = Fake(respond)
        self.addCleanup(fake.close)
        lines, _ = stream_script(fake, 1, "--long-poll", "--since", "0")
        self.assertEqual(json.loads(lines[0])["seq"], 10)
        self.assertEqual(fake.requests[1][0]["since"], ["9"])


class Triage(unittest.TestCase):
    def test_default_asks_for_technical_and_owner_and_prints_the_proposal(self):
        triaged = dict(ev(1), event="decision.triaged", triage_class="technical",
                       proposed_answer="retry")
        fake = Fake(lambda f, h, q: json_reply(h, {"events": [triaged], "last_seq": 1}))
        self.addCleanup(fake.close)
        out = run_script(fake, "--once", "--since", "0", timeout=20)
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertEqual(fake.requests[0][0]["class"], ["technical,owner"])
        got = json.loads(out.stdout.splitlines()[0])
        self.assertEqual((got["triage_class"], got["proposed_answer"]), ("technical", "retry"))

    def test_class_flag_replaces_the_default(self):
        # an event, not an empty answer: `--once` only exits after a batch of events
        fake = Fake(lambda f, h, q: json_reply(h, {"events": [ev(1)], "last_seq": 1}))
        self.addCleanup(fake.close)
        out = run_script(fake, "--once", "--since", "0", "--class", "owner", "--class", "noise",
                         timeout=20)
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertEqual(fake.requests[0][0]["class"], ["owner,noise"])

    def test_include_unclassified_sends_no_filter_and_hides_noise_only(self):
        events = [ev(1), dict(ev(2), triage_class="noise"),
                  dict(ev(3), triage_class="owner", proposed_answer="x")]
        fake = Fake(lambda f, h, q: json_reply(h, {"events": events, "last_seq": 3}))
        self.addCleanup(fake.close)
        out = run_script(fake, "--once", "--since", "0", "--include-unclassified", timeout=20)
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertNotIn("class", fake.requests[0][0])
        self.assertEqual([json.loads(x)["seq"] for x in out.stdout.splitlines()], [1, 3])


class Sse(unittest.TestCase):
    def test_drop_before_first_event_keeps_the_start_position(self):
        def respond(f, h, q):
            n = len(f.requests)
            if n == 1:
                json_reply(h, {"events": [], "last_seq": 7})  # the current end
            elif n == 2:
                sse_reply(h, [])  # drops before any event
            else:
                sse_reply(h, [ev(8)])

        fake = Fake(respond)
        self.addCleanup(fake.close)
        lines, err = stream_script(fake, 1)
        self.assertEqual([json.loads(line)["seq"] for line in lines], [8], err)
        self.assertEqual([q.get("since") for q, _ in fake.requests[:3]], [None, ["7"], ["7"]])
        self.assertEqual(fake.requests[2][1].get("Accept"), "text/event-stream")

    def test_streams_that_end_at_once_back_off(self):
        times = []

        def respond(f, h, q):
            times.append(time.monotonic())
            sse_reply(h, [ev(1)] if len(f.requests) == 3 else [], ping=False)

        fake = Fake(respond)
        self.addCleanup(fake.close)
        lines, err = stream_script(fake, 1, "--since", "0")
        self.assertEqual(len(lines), 1, err)
        self.assertGreaterEqual(times[2] - times[0], 2.5)  # 1s, then 2s

    def test_reconnect_asks_since_last_seq(self):
        def respond(f, h, q):
            if len(f.requests) == 1:
                sse_reply(h, [ev(1), ev(2)])  # then the stream drops
            else:
                sse_reply(h, [ev(2), ev(3)])

        fake = Fake(respond)
        self.addCleanup(fake.close)
        lines, err = stream_script(fake, 3, "--since", "0")
        self.assertEqual([json.loads(line)["seq"] for line in lines], [1, 2, 3], err)
        self.assertEqual(fake.requests[0][1].get("Accept"), "text/event-stream")
        self.assertEqual(fake.requests[1][0]["since"], ["2"])
        self.assertNotIn(TOKEN, err)

    def test_falls_back_to_long_poll_when_server_sends_no_stream(self):
        fake = Fake(lambda f, h, q: json_reply(h, {"events": [ev(5)], "last_seq": 5}))
        self.addCleanup(fake.close)
        lines, _ = stream_script(fake, 1, "--since", "0")
        self.assertEqual(json.loads(lines[0])["seq"], 5)


class Refusal(unittest.TestCase):
    def test_404_is_logged_with_its_status_and_path(self):
        fake = Fake(lambda f, h, q: json_reply(h, {"error": "nope"}, 404))
        self.addCleanup(fake.close)
        out = run_script(fake, "--once")
        self.assertEqual(out.returncode, 1, out.stderr)
        self.assertIn("daemon answered 404 for /decisions/events", out.stderr)
        self.assertNotIn(TOKEN, out.stdout + out.stderr)

    def test_401_exits_2_and_never_prints_the_token(self):
        fake = Fake(lambda f, h, q: json_reply(h, {"events": [], "last_seq": 0}))
        self.addCleanup(fake.close)
        out = run_script(fake, "--once", token="wrong-" + TOKEN)
        self.assertEqual(out.returncode, 2)
        self.assertEqual(out.stdout, "")
        self.assertNotIn(TOKEN, out.stdout + out.stderr)


if __name__ == "__main__":
    unittest.main()
