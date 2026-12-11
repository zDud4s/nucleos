"""Local queue of node closes that could not reach the daemon.

Entries live in <tree dir>/pending/<seq>-<tool>.json and are replayed later. One entry per
(node, transition): adding the same key again is a no-op.
"""
from __future__ import annotations

import json
import urllib.error

import tree_state as ts

MAX_ENTRY_BYTES = 256 * 1024
MAX_ENTRIES = 1000
_RETRIES = 3


def backoff_delays() -> tuple[int, ...]:
    """Seconds to wait before each retry: three retries, doubling."""
    return tuple(2 ** i for i in range(_RETRIES))


def _pending_dir(tree_id: str):
    # Attribute lookup at call time, so tests can patch ts.tree_dir.
    return ts.tree_dir(tree_id) / "pending"


def _read_entry(path):
    try:
        with open(path, "rb") as fh:
            raw = fh.read(MAX_ENTRY_BYTES + 1)
        if len(raw) > MAX_ENTRY_BYTES:
            return None
        data = json.loads(raw.decode("utf-8"))
    except (OSError, ValueError):
        return None
    if not isinstance(data, dict) or not isinstance(data.get("seq"), int):
        return None
    return data


def _entries(tree_id: str) -> list[tuple]:
    base = _pending_dir(tree_id)
    if not base.is_dir():
        return []
    out = []
    for path in base.glob("*.json"):
        data = _read_entry(path)
        if data is not None:
            out.append((data, path))
    out.sort(key=lambda item: item[0]["seq"])
    return out[:MAX_ENTRIES]


def list_entries(tree_id: str) -> list[dict]:
    """The queued entries of a tree, oldest first (the public face of `_entries`)."""
    return [data for data, _path in _entries(tree_id)]


def run_add(args) -> dict:
    tree_id = ts.resolve_tree_id(args)
    ts.check_id(args.tool, "tool")
    ts.check_id(args.node, "node")
    entries = _entries(tree_id)
    for data, _path in entries:
        if data.get("node") == args.node and data.get("transition") == args.transition:
            return {"added": False, "seq": data["seq"], "pending": len(entries)}
    try:
        payload = json.loads(args.payload) if isinstance(args.payload, str) else args.payload
    except ValueError:
        payload = args.payload
    seq = max((d["seq"] for d, _ in entries), default=0) + 1
    base = _pending_dir(tree_id)
    base.mkdir(parents=True, exist_ok=True)
    entry = {"seq": seq, "node": args.node, "transition": args.transition,
             "tool": args.tool, "payload": payload}
    (base / f"{seq}-{args.tool}.json").write_text(json.dumps(entry), encoding="utf-8")
    return {"added": True, "seq": seq, "pending": len(entries) + 1}


def deliver(tree_id: str, node: str, transition: str, tool: str, payload, call, sleep=None) -> dict:
    """Try `call(tool, payload)` once plus three retries with backoff (1, 2, 4 s). When every
    attempt raises (daemon down, network error), queue the payload in pending/ and say so.
    `call` and `sleep` are injected; the real ones are `daemon_call` and `time.sleep`."""
    import time
    sleep = sleep or time.sleep
    delays = backoff_delays()
    last = None
    for attempt in range(len(delays) + 1):
        try:
            return {"sent": True, "attempts": attempt + 1, "answer": call(tool, payload)}
        except OSError as error:  # URLError and timeouts are OSErrors
            last = error
            if attempt < len(delays):
                sleep(delays[attempt])
    queued = run_add(argparse_ns(tree=tree_id, node=node, transition=transition, tool=tool, payload=payload))
    return {"sent": False, "attempts": len(delays) + 1, "error": str(last), "queued": queued["added"],
            "pending": queued["pending"]}


def argparse_ns(**kw):
    import argparse
    return argparse.Namespace(**kw)


_ROUTES = {"node_close": ("POST", "/nodes/{id}/close"), "node_update": ("PATCH", "/nodes/{id}"),
           "node_open": ("POST", "/nodes")}


def daemon_call(tool: str, payload):
    """One real request to the daemon for a node_* payload (`id` in the payload names the node)."""
    import os
    import urllib.request
    import tree_doctor
    if tool not in _ROUTES:
        raise ts.TreeError(f"cannot send {tool}: only {', '.join(_ROUTES)}")
    method, route = _ROUTES[tool]
    body = {k: v for k, v in dict(payload).items() if k != "id"}
    url = (os.environ.get("NUCLEOS_DAEMON_URL") or tree_doctor.DEFAULT_DAEMON_URL).rstrip("/")
    url += route.format(id=dict(payload).get("id", ""))
    headers = {"Content-Type": "application/json"}
    token = tree_doctor._real_token()
    if token:
        headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(url, data=json.dumps(body).encode("utf-8"), headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=15) as resp:
            return json.loads(resp.read().decode("utf-8") or "null")
    except urllib.error.HTTPError as error:  # the daemon answered: a refusal is not a network failure
        raise ts.TreeError(f"{tool} refused ({error.code}): {error.read().decode('utf-8', 'replace')[:200]}")


def run_send(args) -> dict:
    tree_id = ts.resolve_tree_id(args)
    payload = json.loads(args.payload)
    return {"verb": "pending", **deliver(tree_id, args.node, args.transition, args.tool, payload, daemon_call)}


def run_replay(args) -> dict:
    """Send every queued entry once, oldest first; a delivered entry is removed, a failure stops."""
    tree_id = ts.resolve_tree_id(args)
    sent = 0
    for data, path in _entries(tree_id):
        try:
            daemon_call(data["tool"], data["payload"])
        except OSError as error:
            return {"verb": "pending", "replayed": sent, "stopped": str(error), "pending": len(_entries(tree_id))}
        path.unlink(missing_ok=True)
        sent += 1
    return {"verb": "pending", "replayed": sent, "pending": 0}


def run_list(args) -> dict:
    return {"pending": [d for d, _ in _entries(ts.resolve_tree_id(args))]}


def run_clear(args) -> dict:
    tree_id = ts.resolve_tree_id(args)
    removed = 0
    for data, path in _entries(tree_id):
        if getattr(args, "all", False) or (
            data.get("node") == args.node and data.get("transition") == args.transition
        ):
            try:
                path.unlink()
                removed += 1
            except OSError:
                pass
    return {"removed": removed}


def configure(parser) -> None:
    sub = parser.add_subparsers(dest="pending_action", required=True)
    add = sub.add_parser("add", help="queue a close that could not reach the daemon")
    ts.add_tree_arg(add)
    add.add_argument("--node", required=True)
    add.add_argument("--transition", required=True)
    add.add_argument("--tool", required=True)
    add.add_argument("--payload", required=True, help="JSON payload to replay")
    lst = sub.add_parser("list", help="list queued entries in seq order")
    ts.add_tree_arg(lst)
    snd = sub.add_parser("send", help="call the daemon with 3 retries and backoff; queue the payload if it stays down")
    ts.add_tree_arg(snd)
    snd.add_argument("--node", required=True)
    snd.add_argument("--transition", required=True)
    snd.add_argument("--tool", required=True, choices=sorted(_ROUTES))
    snd.add_argument("--payload", required=True, help="the node_* args as JSON (with `id`)")
    rep = sub.add_parser("replay", help="send the queued entries once, oldest first")
    ts.add_tree_arg(rep)
    clr = sub.add_parser("clear", help="drop one entry by key, or all")
    ts.add_tree_arg(clr)
    clr.add_argument("--node")
    clr.add_argument("--transition")
    clr.add_argument("--all", action="store_true")


def run(args) -> dict:
    action = args.pending_action
    if action == "add":
        return run_add(args)
    if action == "list":
        return run_list(args)
    if action == "send":
        return run_send(args)
    if action == "replay":
        return run_replay(args)
    return run_clear(args)


def register(verbs: dict) -> None:
    verbs["pending"] = (configure, run)
