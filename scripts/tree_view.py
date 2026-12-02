#!/usr/bin/env python3
"""The TREES screen of `scripts/heavy_watch.py`: the daemon's work trees, live.

Data comes from the daemon over HTTP (urllib only): `GET /trees/overview` for the trees, and per
live tree `GET /trees/{id}` (its root node id) and `GET /nodes/tree/{root}?view=brief` for the
nodes. `/trees/overview` is slow (a minute on a big database), so two background threads poll
and the screen only ever reads the last snapshot; it never blocks on the network.

Everything drawn is a pure function of a snapshot (`render_trees`), so tests feed it fake JSON.
"""

from __future__ import annotations

import datetime
import json
import os
import re
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path

# Set by heavy_watch (`tree_view.HW = <its module>`) so the layout helpers are shared, not copied.
HW = None

DEFAULT_PORT = 8791
POLL_S = 2.0
OVERVIEW_TIMEOUT = 120.0  # the overview is a heavy query; the screen shows the last answer meanwhile
NODES_TIMEOUT = 5.0
FINISHED_WINDOW_S = 2 * 3600
TERMINAL_BRANCH = {"merged", "parked", "dropped"}  # core/src/tree_job/model.rs TERMINAL_STATES


def _hw():
    global HW
    if HW is None:
        sys.path.insert(0, str(Path(__file__).resolve().parent))
        import heavy_watch  # noqa: PLC0415
        HW = heavy_watch
    return HW


# ------------------------------------------------------------------ daemon access

def base_url() -> str:
    port = os.environ.get("NUCLEOS_PORT", "").strip()
    return f"http://127.0.0.1:{int(port) if port.isdigit() and int(port) else DEFAULT_PORT}"


def core_exe() -> Path:
    if os.environ.get("NUCLEOS_CORE_EXE"):
        return Path(os.environ["NUCLEOS_CORE_EXE"])
    dev = Path(os.environ.get("NUCLEOS_DEV_HOME") or r"C:\nucleos-dev")
    name = "nucleos-core.exe" if os.name == "nt" else "nucleos-core"
    return dev / "run" / name


class Client:
    """Authenticated GETs against the daemon. The token is read once (env `NUCLEOS_TOKEN`, else
    `nucleos-core --print-token`) and kept in memory; a 401 drops it and asks again once."""

    def __init__(self, url: str | None = None):
        self.url = url or base_url()
        self._token: str | None = os.environ.get("NUCLEOS_TOKEN") or None

    def token(self) -> str | None:
        if self._token is None:
            try:
                out = subprocess.run([str(core_exe()), "--print-token"], capture_output=True,
                                     text=True, timeout=10).stdout.strip()
            except (OSError, subprocess.SubprocessError):
                out = ""
            self._token = out or None
        return self._token

    def get(self, path: str, timeout: float = 1.0):
        for attempt in (0, 1):
            headers = {"Authorization": f"Bearer {self.token()}"} if self.token() else {}
            req = urllib.request.Request(self.url + path, headers=headers)
            try:
                with urllib.request.urlopen(req, timeout=timeout) as resp:
                    return json.loads(resp.read().decode("utf-8"))
            except urllib.error.HTTPError as exc:
                if exc.code == 401 and attempt == 0 and "NUCLEOS_TOKEN" not in os.environ:
                    self._token = None
                    continue
                raise
        return None

    def reachable(self) -> bool:
        try:
            with urllib.request.urlopen(self.url + "/health", timeout=1.0):
                return True
        except urllib.error.HTTPError:
            return True  # it answered
        except (OSError, ValueError):
            return False


class Poller:
    """Keeps a snapshot fresh from two daemon threads. `snapshot()` is what the screen draws."""

    def __init__(self, client: Client | None = None):
        self.client = client or Client()
        self._lock = threading.Lock()
        self._snap: dict = {"url": self.client.url, "overview": None, "nodes": {}, "error": None}
        self._roots: dict[str, str] = {}
        self._started = False

    def snapshot(self) -> dict:
        with self._lock:
            return {**self._snap, "nodes": dict(self._snap["nodes"])}

    def _set(self, **kw) -> None:
        with self._lock:
            self._snap.update(kw)

    def start(self) -> None:
        if self._started:
            return
        self._started = True
        for target in (self._overview_loop, self._nodes_loop):
            threading.Thread(target=target, daemon=True).start()

    def _overview_loop(self) -> None:
        while True:
            self.poll_overview()
            time.sleep(POLL_S)

    def _nodes_loop(self) -> None:
        while True:
            self.poll_nodes()
            time.sleep(POLL_S)

    def poll_overview(self) -> None:
        if not self.client.reachable():
            self._set(error=f"daemon not reachable at {self.client.url}")
            return
        try:
            data = self.client.get("/trees/overview", OVERVIEW_TIMEOUT)
            self._set(overview=list((data or {}).get("trees") or []), error=None)
        except (OSError, ValueError, urllib.error.URLError) as exc:
            self._set(error=f"daemon not reachable at {self.client.url} ({type(exc).__name__})")

    def poll_nodes(self) -> None:
        snap = self.snapshot()
        wanted = [t["id"] for t in snap["overview"] or [] if is_active(t)]
        nodes = {}
        for tid in wanted:
            try:
                if tid not in self._roots:
                    self._roots[tid] = self.client.get(f"/trees/{tid}", NODES_TIMEOUT)["root_node_id"]
                got = self.client.get(f"/nodes/tree/{self._roots[tid]}?view=brief", NODES_TIMEOUT)
                nodes[tid] = list((got or {}).get("nodes") or [])
            except (OSError, ValueError, KeyError, TypeError, urllib.error.URLError):
                nodes[tid] = snap["nodes"].get(tid, [])
        self._set(nodes=nodes)


# ------------------------------------------------------------------ classification

def parse_ts(ts) -> float | None:
    """Epoch seconds of an RFC 3339 stamp; fractions are cut to microseconds (the daemon writes
    nanoseconds)."""
    text = re.sub(r"(\.\d{6})\d+", lambda m: m.group(1), str(ts).replace("Z", "+00:00"))
    try:
        return datetime.datetime.fromisoformat(text).timestamp()
    except (ValueError, TypeError):
        return None


def is_active(tree: dict) -> bool:
    """An open tree with a branch that is not at rest (queued, building, fixing, ...)."""
    return tree.get("state") != "finished" and any(
        b.get("state") not in TERMINAL_BRANCH for b in tree.get("branches") or [])


def last_activity(tree: dict) -> float | None:
    stamps = [parse_ts(e.get("at")) for e in tree.get("timeline") or []]
    stamps.append(parse_ts(tree.get("created_at")))
    stamps = [s for s in stamps if s is not None]
    return max(stamps) if stamps else None


def split_trees(trees: list[dict], now: float) -> tuple[list[dict], list[dict]]:
    """(active trees, recently finished trees), each newest first. A tree at rest (finished, or
    open with every branch merged/parked/dropped) counts as finished while its last activity is
    inside the window; older ones, and stale open trees nobody is working on, are not shown."""
    active = [t for t in trees if is_active(t)]
    done = [t for t in trees if not is_active(t)
            and (last_activity(t) or 0) >= now - FINISHED_WINDOW_S]
    key = lambda t: last_activity(t) or 0  # noqa: E731
    return sorted(active, key=key, reverse=True), sorted(done, key=key, reverse=True)


# ------------------------------------------------------------------ drawing

ICONS = {"running": ("●", "CYAN"), "done": ("✓", "GREEN"), "failed": ("✗", "RED"),
         "blocked": ("!", "YELLOW"), "handoff": ("!", "YELLOW"), "planned": ("○", "DIM")}


def icon(status: str) -> str:
    hw = _hw()
    glyph, colour = ICONS.get(status, ("○", "DIM"))
    return f"{getattr(hw, colour)}{glyph}{hw.RESET}"


def tree_title(tree: dict, width: int = 34) -> str:
    title = tree.get("id") if tree.get("title_is_fallback") or not tree.get("title") else tree["title"]
    title = str(title)
    return title if len(title) <= width else title[:width - 1] + "…"


def ctx_pct(node: dict) -> str:
    peak, budget = node.get("context_peak"), node.get("budget_tokens")
    if isinstance(peak, (int, float)) and isinstance(budget, (int, float)) and budget > 0:
        return f"ctx {round(100 * peak / budget)}%"
    return ""


def tree_state(tree: dict, nodes: list[dict]) -> tuple[str, str]:
    """(word, colour name) for a tree header."""
    if tree.get("state") == "finished" or not is_active(tree):
        return "finished", "DIM"
    if any(n.get("status") == "running" for n in nodes):
        return "running", "CYAN"
    return ("waiting", "YELLOW") if tree.get("waiting_on_owner") else ("idle", "DIM")


def ordered_rows(nodes: list[dict]) -> list[tuple[dict, str]]:
    """The nodes as (node, connector prefix) in depth-first order under the root. The root node
    itself is the tree header, so it is left out; its children hang from the header."""
    by_parent: dict[str | None, list[dict]] = {}
    ids = {n["id"] for n in nodes}
    root_ids = {n["id"] for n in nodes if n.get("kind") == "root"}
    for n in nodes:
        if n["id"] in root_ids:
            continue
        parent = n.get("parent_id")
        # A node whose parent is the root (or unknown) hangs from the header.
        by_parent.setdefault(None if parent in root_ids or parent not in ids else parent, []).append(n)
    for kids in by_parent.values():
        kids.sort(key=lambda n: (n.get("created_at") or "", n.get("updated_at") or "", n["id"]))
    rows: list[tuple[dict, str]] = []

    def walk(parent, prefix):
        kids = by_parent.get(parent, [])
        for i, n in enumerate(kids):
            last = i == len(kids) - 1
            rows.append((n, prefix + ("└ " if last else "├ ")))
            walk(n["id"], prefix + ("  " if last else "│ "))

    walk(None, "  ")
    return rows


def job_matches(job: dict, tree_id: str, node: dict) -> bool:
    """A broker job belongs to a leaf when its held record names the leaf (`agent`, or the
    session) or when it ran in the worktree the daemon makes for the branch,
    `<tree id>-<branch>`; the leaf's title is the branch name."""
    if job.get("agent") and str(job["agent"]) in (node.get("id"), f"leaf-{node.get('id')}"):
        return True
    if job.get("session") and job["session"] == node.get("session_id"):
        return True
    return bool(job.get("worktree")) and job["worktree"] == f"{tree_id}-{node.get('title')}"


def job_text(job: dict) -> str:
    hw = _hw()
    parts = [job.get("kind") or "?", job.get("phase") or "", job.get("elapsed") or ""]
    if job.get("pct") is not None:
        parts[1] = f"{parts[1]} {job['pct']}%".strip()
    text = f" {hw.DIM}·{hw.RESET} ".join(p for p in parts if p)
    if job.get("failed"):
        text += f" {hw.DIM}·{hw.RESET} {hw.RED}{job['failed']} failed{hw.RESET}"
    return text


def tree_lines(tree: dict, nodes: list[dict], jobs: list[dict]) -> list[str]:
    hw = _hw()
    word, colour = tree_state(tree, nodes)
    cost = (tree.get("cost") or {}).get("usd")
    head = (f"{hw.BOLD}▾ {tree_title(tree)}{hw.RESET}   {getattr(hw, colour)}{word}{hw.RESET}"
            + (f"   ${cost:.2f}" if isinstance(cost, (int, float)) else ""))
    if tree.get("waiting_on_owner"):
        n = len(tree.get("waiting") or []) or 1
        head += f"   {hw.YELLOW}{n} waiting on you{hw.RESET}"
    lines = [head]
    rows = ordered_rows(nodes)
    tw = max((len(str(n.get("title") or "")) for n, _ in rows), default=0)
    tw = min(tw, 30)
    kw = max((len(str(n.get("kind") or "")) for n, _ in rows), default=0)
    sw = max((len(str(n.get("status") or "")) for n, _ in rows), default=0)
    for n, prefix in rows:
        title = str(n.get("title") or n["id"])
        title = title if len(title) <= tw else title[:tw - 1] + "…"
        status = str(n.get("status") or "")
        cells = [hw.pad(title, tw), hw.pad(f"{hw.DIM}{n.get('kind') or ''}{hw.RESET}", kw),
                 hw.pad(status, sw)]
        if status == "done":
            cells[2] = f"{hw.GREEN}{hw.pad(status, sw)}{hw.RESET}"
        elif status in ("failed",):
            cells[2] = f"{hw.RED}{hw.pad(status, sw)}{hw.RESET}"
        elif status in ("blocked", "handoff"):
            cells[2] = f"{hw.YELLOW}{hw.pad(status, sw)}{hw.RESET}"
        elif status == "planned":
            cells[2] = f"{hw.DIM}{hw.pad(status, sw)}{hw.RESET}"
        extra = []
        if status == "running":
            if ctx_pct(n):
                extra.append(ctx_pct(n))
            for job in jobs:
                if job_matches(job, tree["id"], n):
                    extra.append(job_text(job))
                    break
        lines.append(f"{hw.DIM}{prefix}{hw.RESET}{icon(status)} " + "  ".join(cells)
                     + (("   " + "   ".join(extra)) if extra else ""))
    return lines


def finished_line(tree: dict) -> str:
    hw = _hw()
    cost = (tree.get("cost") or {}).get("usd")
    return (f"{hw.DIM}▸ {tree_title(tree)}   finished"
            + (f"   ${cost:.2f}" if isinstance(cost, (int, float)) else "") + hw.RESET)


def tabs(active: str) -> str:
    hw = _hw()
    def tab(key, name):
        text = f"[{key}] {name}"
        return f"{hw.BOLD}{text}{hw.RESET}" if name == active else f"{hw.DIM}{text}{hw.RESET}"
    return tab("b", "broker") + "   " + tab("t", "trees")


def render_trees(snap: dict, cols: int, rows: int, jobs: list[dict] | None = None,
                 now: float | None = None) -> list[str]:
    """One screenful of the trees screen, clipped to `cols` x `rows`."""
    hw = _hw()
    now = time.time() if now is None else now
    out = [tabs("trees")]
    if snap.get("error"):
        out.append(f"{hw.DIM}{snap['error']}{hw.RESET}")
    trees = snap.get("overview")
    if trees is None:
        if not snap.get("error"):
            out.append(f"{hw.DIM}loading…{hw.RESET}")
    else:
        active, done = split_trees(trees, now)
        out.append(f"{hw.BOLD}TREES ({len(active)}){hw.RESET}")
        for t in active:
            out += tree_lines(t, snap.get("nodes", {}).get(t["id"], []), jobs or [])
        out += [finished_line(t) for t in done]
    if len(out) > rows:
        out = out[:rows - 1] + [f"{hw.YELLOW}… {len(out) - rows + 1} more lines: enlarge the terminal{hw.RESET}"]
    return [hw.clip(line, cols) for line in out]


# ------------------------------------------------------------------ keys

class Keys:
    """Non-blocking single-key reads. Without a TTY on stdin every read is None."""

    def __init__(self):
        self.tty = False
        self._old = None

    def __enter__(self):
        try:
            self.tty = sys.stdin.isatty()
        except (AttributeError, ValueError):
            self.tty = False
        if self.tty and os.name != "nt":
            import termios
            import tty
            self._fd = sys.stdin.fileno()
            self._old = termios.tcgetattr(self._fd)
            tty.setcbreak(self._fd)
        return self

    def __exit__(self, *exc):
        if self._old is not None:
            import termios
            termios.tcsetattr(self._fd, termios.TCSADRAIN, self._old)
        return False

    def read(self) -> str | None:
        if not self.tty:
            return None
        if os.name == "nt":
            import msvcrt
            if msvcrt.kbhit():
                ch = msvcrt.getwch()
                if ch in ("\x00", "\xe0"):  # a function/arrow key: the second char is its code
                    msvcrt.getwch()
                    return None
                return ch.lower()
            return None
        import select
        if select.select([sys.stdin], [], [], 0)[0]:
            return sys.stdin.read(1).lower()
        return None

    def wait(self, seconds: float) -> str | None:
        """Sleep up to `seconds`, returning early with the first key pressed."""
        end = time.time() + seconds
        while time.time() < end:
            k = self.read()
            if k:
                return k
            time.sleep(0.05)
        return None

