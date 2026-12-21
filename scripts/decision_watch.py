"""Streams the daemon's decision events, one JSON line each, for a Monitor.

    python scripts/decision_watch.py [--since N] [--owner-only] [--kind K ...] [--once]
                                     [--class C ...] [--include-unclassified]
                                     [--long-poll] [--verbose]

Reads `GET /decisions/events` (spec 2026-12-14, 3.5): SSE by default, long-poll with
`--long-poll` or when the server does not answer with an event stream. stdout carries only the
event lines (flushed, ASCII-escaped JSON so no console encoding can refuse one), diagnostics go to
stderr. The last `seq` seen is kept in memory and asked for again (`since=`) after every drop; the
wait between attempts grows 1s -> 15s. An event whose `seq` is not past the last one is skipped, so
a resume never repeats one. Without `--since` the current end is read first (`wait=0`), so there is
a `seq` to resume from even when the next connection drops before any event.

Triage (decision.triaged events): by default the watcher follows only triaged, non-noise
decisions, asking the server for `class=technical,owner`; each line carries `triage_class` and
`proposed_answer`. `--class` replaces that set (`noise` included, repeatable or comma
separated). `--include-unclassified` drops the server filter and keeps every event except those
classified `noise`, so a decision whose triage failed (a plain decision.created) still shows.

The token comes from `NUCLEOS_TOKEN` or `nucleos-core --print-token` (or the checkout's control
token, as scripts/refresh-models.py reads it); the port from `NUCLEOS_PORT`. The token is sent
only as the Authorization header and is never printed, not even by `--verbose`.

Exit: 0 after `--once` printed its first batch (or Ctrl+C); 1 when `--once` hits a failure; 2 when
the daemon refuses the token or no token is found.
"""
from __future__ import annotations

import argparse
import http.client
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_PORT = "8791"  # daemon_client::DEFAULT_PORT
PATH = "/decisions/events"
WAIT_S = 25  # long-poll wait; the server caps it at 55
BACKOFF_MIN, BACKOFF_MAX = 1.0, 15.0

_secret: list[str] = []  # the token, kept only to scrub it from anything written


def log(msg: str) -> None:
    for s in _secret:
        msg = msg.replace(s, "***")
    print(f"decision_watch: {msg}", file=sys.stderr, flush=True)


def daemon_url() -> str:
    return f"http://127.0.0.1:{os.environ.get('NUCLEOS_PORT') or DEFAULT_PORT}"


def read_token() -> str | None:
    override = os.environ.get("NUCLEOS_TOKEN")
    if override:
        return override.strip() or None
    on_path = shutil.which("nucleos-core")
    if on_path:
        try:
            out = subprocess.run([on_path, "--print-token"], capture_output=True, text=True,
                                 timeout=20)
            if out.returncode == 0 and out.stdout.strip():
                return out.stdout.strip()
        except (OSError, subprocess.SubprocessError):
            pass
    try:
        spec = importlib.util.spec_from_file_location("ask_daemon",
                                                      ROOT / "core" / "hooks" / "ask_daemon.py")
        hook = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(hook)
        token, _ = hook.read_control_token(str(ROOT))
        return token or None
    except Exception:  # no token is reported by the caller, without detail
        return None


def build_url(args, since: int | None, wait: int | None) -> str:
    q: list[tuple[str, str]] = []
    if since is not None:
        q.append(("since", str(since)))
    if args.owner_only:
        q.append(("owner_only", "true"))
    if args.kind:
        q.append(("kind", ",".join(args.kind)))  # the server refuses a repeated `kind=`
    classes = class_filter(args)
    if classes:
        q.append(("class", ",".join(classes)))
    if wait is not None:
        q.append(("wait", str(wait)))
    return f"{daemon_url()}{PATH}" + ("?" + urllib.parse.urlencode(q) if q else "")


DEFAULT_CLASSES = ["technical", "owner"]


def class_filter(args) -> list[str]:
    """The classes sent as `class=`; empty with `--include-unclassified` (no server filter)."""
    if args.include_unclassified:
        return []
    given = [c.strip() for item in args.cls or [] for c in item.split(",") if c.strip()]
    return given or DEFAULT_CLASSES


def emit(event: dict) -> None:
    sys.stdout.write(json.dumps(event, separators=(",", ":")) + "\n")
    sys.stdout.flush()


class Refused(Exception):
    """The daemon answered 401/403: retrying cannot help."""


OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))  # loopback: no proxy


def open_stream(url: str, token: str, sse: bool, timeout: float):
    headers = {"Authorization": f"Bearer {token}"}
    if sse:
        headers["Accept"] = "text/event-stream"
    try:
        return OPENER.open(urllib.request.Request(url, headers=headers), timeout=timeout)
    except urllib.error.HTTPError as err:
        err.close()
        if err.code in (401, 403):
            raise Refused(f"daemon answered {err.code}") from None
        raise ConnectionError(
            f"daemon answered {err.code} for {urllib.parse.urlparse(url).path}") from None


class Watcher:
    def __init__(self, args, token: str):
        self.args, self.token = args, token
        self.last: int | None = args.since  # last seq seen, or the `--since` start
        self.sse = not args.long_poll
        self.delay = BACKOFF_MIN

    def take(self, event: dict) -> None:
        if self.args.include_unclassified and event.get("triage_class") == "noise":
            seq = event.get("seq")  # the cursor still moves past a hidden event
            if isinstance(seq, int) and (self.last is None or seq > self.last):
                self.last = seq
            return
        seq = event.get("seq")
        if isinstance(seq, int) and self.last is not None and seq <= self.last:
            return
        emit(event)
        if isinstance(seq, int):
            self.last = seq  # only once it is out

    def long_poll_once(self, wait: int) -> int:
        """One long-poll request; returns the number of events emitted."""
        url = build_url(self.args, self.last, wait)
        with open_stream(url, self.token, False, wait + 20) as resp:
            body = json.loads(resp.read().decode("utf-8"))
        n = 0
        for ev in body.get("events") or []:
            before = self.last
            self.take(ev)
            n += self.last != before
        if body.get("truncated"):
            log("history truncated: events before the first retained one were pruned")
        last_seq = body.get("last_seq")
        if isinstance(last_seq, int) and (self.last is None or last_seq > self.last):
            self.last = last_seq  # filters never hold the cursor back
        return n

    def sse_session(self) -> bool:
        """Reads an SSE stream until it ends. False when the server did not send one."""
        url = build_url(self.args, self.last, None)
        with open_stream(url, self.token, True, WAIT_S + 35) as resp:
            if "text/event-stream" not in (resp.headers.get("Content-Type") or ""):
                return False
            data: list[str] = []
            for raw in resp:
                self.delay = BACKOFF_MIN  # the stream is alive
                line = raw.decode("utf-8").rstrip("\r\n")
                if line.startswith(":"):
                    continue  # ping
                if line.startswith("data:"):
                    data.append(line[5:].lstrip(" "))
                elif line == "" and data:
                    try:
                        ev = json.loads("\n".join(data))
                    except ValueError:
                        log("skipped an unparsable SSE frame")
                    else:
                        if isinstance(ev, dict):
                            self.take(ev)
                    data = []
            return True

    def backoff(self) -> None:
        time.sleep(self.delay)
        self.delay = min(self.delay * 2, BACKOFF_MAX)

    def run(self) -> int:
        while True:
            try:
                positioning = self.last is None  # no `--since`: fix the start before listening
                if self.sse and not positioning and not self.args.once:
                    if not self.sse_session():
                        log("server sent no event stream, using long-poll")
                        self.sse = False
                        continue
                    log(f"stream ended, reconnecting in {self.delay:.0f}s")
                    self.backoff()
                    continue
                n = self.long_poll_once(0 if positioning else WAIT_S)
                self.delay = BACKOFF_MIN
                if self.args.once and n:
                    return 0
                if self.last is None:
                    raise ValueError("no last_seq in the answer")
            except Refused as exc:
                log(str(exc))
                return 2
            except (urllib.error.URLError, OSError, http.client.HTTPException,
                    ConnectionError, ValueError) as exc:
                # The class, or the status line of an HTTP answer (path only, no query or
                # header): the token never goes in here.
                what = str(exc) if isinstance(exc, ConnectionError) and str(exc) \
                    else type(exc).__name__
                log(f"{what}; retrying in {self.delay:.0f}s")
                if self.args.once:
                    return 1
                self.backoff()


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="One JSON line per decision event on stdout.")
    ap.add_argument("--since", type=int, default=None,
                    help="start after this seq (0 = retained history); default: only new events")
    ap.add_argument("--owner-only", action="store_true", help="only owner-bound events")
    ap.add_argument("--kind", action="append", default=[], help="decision kind (repeatable)")
    ap.add_argument("--class", dest="cls", action="append", default=[],
                    help="triage class to follow: noise, technical, owner (repeatable or "
                         "comma separated; default technical,owner)")
    ap.add_argument("--include-unclassified", action="store_true",
                    help="no class filter: also show events with no triage class (triage "
                         "failed); noise is still hidden")
    ap.add_argument("--once", action="store_true", help="exit after the first batch of events")
    ap.add_argument("--long-poll", action="store_true", help="never use SSE")
    ap.add_argument("--verbose", action="store_true", help="log each connection to stderr")
    args = ap.parse_args(argv)
    token = read_token()
    if not token:
        log("no daemon token found; set NUCLEOS_TOKEN")
        return 2
    _secret.append(token)
    if args.verbose:
        log(f"watching {daemon_url()}{PATH} since={args.since} owner_only={args.owner_only} "
            f"kind={args.kind} class={class_filter(args)} mode={'long-poll' if args.long_poll or args.once else 'sse'}")
    try:
        return Watcher(args, token).run()
    except KeyboardInterrupt:
        return 0


if __name__ == "__main__":
    sys.exit(main())
