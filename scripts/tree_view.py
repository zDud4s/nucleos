#!/usr/bin/env python3
"""The TREES screen of `scripts/heavy_watch.py`: the daemon's work trees, live.

Keys: up/down (j/k) move the selection over the tree headers, Enter opens the selected tree
full screen, Esc/Backspace goes back (`handle_key`, pure).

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
        self._snap: dict = {"url": self.client.url, "overview": None, "nodes": {}, "detail": None,
                            "error": None}
        self._roots: dict[str, str] = {}
        self._started = False
        self._want: str | None = None  # the tree open in the detail screen, if any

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
        for target in (self._overview_loop, self._nodes_loop, self._detail_loop):
            threading.Thread(target=target, daemon=True).start()

    def _overview_loop(self) -> None:
        while True:
            self.poll_overview()
            time.sleep(POLL_S)

    def _nodes_loop(self) -> None:
        while True:
            self.poll_nodes()
            time.sleep(POLL_S)

    def select(self, tree_id: str | None) -> None:
        """Which tree the detail screen shows (None: none, so nothing extra is polled)."""
        self._want = tree_id

    def _detail_loop(self) -> None:
        while True:
            self.poll_detail()
            time.sleep(POLL_S)

    def poll_detail(self) -> None:
        """The full node view of the one selected tree: its nodes and its goal."""
        tid = self._want
        if tid is None:
            self._set(detail=None)
            return
        try:
            if tid not in self._roots:
                self._roots[tid] = self.client.get(f"/trees/{tid}", NODES_TIMEOUT)["root_node_id"]
            got = self.client.get(f"/nodes/tree/{self._roots[tid]}?view=full", NODES_TIMEOUT) or {}
            self._set(detail={"id": tid, "nodes": list(got.get("nodes") or []), "goal": got.get("goal")})
        except (OSError, ValueError, KeyError, TypeError, urllib.error.URLError):
            pass  # keep the last detail; the list screen reports an unreachable daemon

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


def is_waiting(tree: dict) -> bool:
    """A tree with an open owner decision, whatever state its branches are in (a tree whose
    branches are all parked is still waiting on the owner, and is the one most easily forgotten)."""
    return bool(tree.get("waiting_on_owner") or tree.get("waiting"))


def max_wait(tree: dict) -> float:
    waits = [w["wait_secs"] for w in tree.get("waiting") or [] if isinstance(w.get("wait_secs"), (int, float))]
    return max(waits, default=0)


def split_sections(trees: list[dict], now: float) -> dict:
    """The three sections of the list. `waiting`: every tree with an open decision, longest wait
    first; `running`: open trees with a branch not at rest, newest first; `finished`: every other
    tree (`finished_all`), of which `finished` are the ones active inside the window, newest first.
    The three counts always add up to the number of trees."""
    key = lambda t: last_activity(t) or 0  # noqa: E731
    waiting = sorted((t for t in trees if is_waiting(t)), key=lambda t: (-max_wait(t), -key(t)))
    running = sorted((t for t in trees if not is_waiting(t) and is_active(t)), key=key, reverse=True)
    rest = [t for t in trees if not is_waiting(t) and not is_active(t)]
    recent = sorted((t for t in rest if key(t) >= now - FINISHED_WINDOW_S), key=key, reverse=True)
    return {"waiting": waiting, "running": running, "finished": recent, "finished_all": len(rest)}


def split_trees(trees: list[dict], now: float) -> tuple[list[dict], list[dict]]:
    """(trees with something to do or answer, recently finished trees)."""
    sec = split_sections(trees, now)
    return sec["waiting"] + sec["running"], sec["finished"]


# ------------------------------------------------------------------ drawing

ICONS = {"running": ("●", "CYAN"), "done": ("✓", "GREEN"), "failed": ("✗", "RED"),
         "blocked": ("!", "YELLOW"), "waiting": ("?", "YELLOW"), "handoff": ("!", "YELLOW"), "planned": ("○", "DIM")}
STALE_YELLOW_S = 15 * 60  # a running leaf quiet this long turns yellow ...
STALE_RED_S = 45 * 60  # ... and red from here
WIDE_COLS = 160  # from this width the list uses two columns, or a broker summary on the right
SIDE_COLS = 44
DONE_ID = "__done__"  # the synthetic row that stands for the collapsed done leaves
REVERSE = "\x1b[7m"


def icon(status: str) -> str:
    hw = _hw()
    glyph, colour = ICONS.get(status, ("○", "DIM"))
    return f"{getattr(hw, colour)}{glyph}{hw.RESET}"


def one_line(text) -> str:
    return " ".join(str(text or "").split())


def trunc(text: str, width: int) -> str:
    return text if len(text) <= width else text[:max(0, width - 1)] + "…"


def fmt_age(secs: float) -> str:
    """`42s`, `31m`, `1h51` up to 10 hours, then whole hours, then days from two days."""
    if secs < 10 * 3600:
        return _hw().fmt_short(secs)
    return f"{int(secs // 3600)}h" if secs < 48 * 3600 else f"{int(secs // 86400)}d"


def lpad(s: str, width: int) -> str:
    return " " * max(0, width - _hw().visible_len(s)) + s


def tree_title(tree: dict, width: int | None = 34) -> str:
    title = tree.get("id") if tree.get("title_is_fallback") or not tree.get("title") else tree["title"]
    title = str(title)
    return title if width is None or len(title) <= width else title[:width - 1] + "…"


def ctx_pct(node: dict) -> str:
    peak, budget = node.get("context_peak"), node.get("budget_tokens")
    if isinstance(peak, (int, float)) and isinstance(budget, (int, float)) and budget > 0:
        return f"ctx {round(100 * peak / budget)}%"
    return ""


def is_leaf(node: dict) -> bool:
    return node.get("kind") not in ("root", "orchestrator")


def age_colour(secs: float | None) -> str:
    hw = _hw()
    if secs is None:
        return hw.DIM
    return hw.RED if secs >= STALE_RED_S else hw.YELLOW if secs >= STALE_YELLOW_S else ""


def node_age(node: dict, tree: dict, now: float) -> float | None:
    """Seconds since the node last moved: its `updated_at`, else the newest timeline entry of the
    branch it carries (a leaf's title is its branch name)."""
    ts = parse_ts(node["updated_at"]) if node.get("updated_at") else None
    if ts is None:
        stamps = [parse_ts(e.get("at")) for b in tree.get("branches") or []
                  if b.get("name") == node.get("title") for e in b.get("timeline") or []]
        stamps = [s for s in stamps if s is not None]
        ts = max(stamps) if stamps else None
    return None if ts is None else max(0.0, now - ts)


def leaf_job(tree: dict, node: dict, jobs: list[dict]) -> dict | None:
    return next((j for j in jobs if job_matches(j, tree["id"], node)), None)


def leaf_stats(tree: dict, nodes: list[dict]) -> tuple[int, int]:
    """(done, total) leaves; without loaded nodes, merged branches over all branches."""
    leaves = [n for n in nodes if is_leaf(n)]
    if leaves:
        return sum(1 for n in leaves if n.get("status") == "done"), len(leaves)
    branches = [b for b in tree.get("branches") or [] if b.get("state") != "dropped"]
    return sum(1 for b in branches if b.get("state") == "merged"), len(branches)


def failing_gate(tree: dict) -> str | None:
    """The first branch whose last gate run was not green."""
    for b in tree.get("branches") or []:
        status = (b.get("gates") or {}).get("last_status")
        if status and status != "green":
            return str(b.get("name"))
    return None


def has_gate_status(tree: dict) -> bool:
    """True when at least one branch has a recorded gate run (`last_status`); live data often has
    none, and `gates 0/29` would then read as a failure."""
    return any((b.get("gates") or {}).get("last_status") for b in tree.get("branches") or [])


def classify_question(text, tree: dict | None = None) -> tuple[str, str]:
    """(kind, short reason) of an open decision, from its free text. The list shows the reason;
    the detail screen keeps the full text. Kinds: gate, scope, blocked, parked, merge, stalled,
    landing, other. The daemon cuts the text, so only its start is reliable."""
    q = one_line(text)
    low = q.lower()
    if "failed after" in low and "automatic fixes" in low:
        m = re.search(r"failed after (\d+) automatic fixes", low)
        reason = f"gate red after {m.group(1)} fixes" if m else "gate red after automatic fixes"
        f = re.search(r"\bFAIL(?:ING|ED)?\b:?\s+([^;|\]]{1,60})", q)
        if f:
            names = [n.strip() for n in f.group(1).split(",") if n.strip()][:2]
            if names:
                reason += ": " + ", ".join(trunc(n, 20) for n in names)
        return "gate", reason
    if "outside its declared paths" in low:
        return "scope", "changed files outside its paths"
    if "reported blocked" in low:
        m = re.search(r"waits-for:\s*([^\s,;.)]+)", q)
        if m:
            return "blocked", "blocked: waits for " + trunc(m.group(1), 28)
        if any(w in low for w in ("missing resource", "resource is missing", "approval", "credential")):
            return "blocked", "blocked: needs approval"
        return "blocked", "blocked"
    if "reported failed" in low:
        return "blocked", "node failed"
    if "only parked branches" in low:
        return "parked", "parked >24h: keep or drop?"
    if "merging" in low and "failed" in low or low.startswith("the merge of branch") and "failed" in low:
        return "merge", "merge into branch failed"
    if "has not moved for" in low:
        return "stalled", "tree stalled: nothing runs"
    if "landing of the tree did not go through" in low:
        return "landing", "landing failed"
    if low.startswith("tree ") and tree is not None and not is_active(tree) and any(
            b.get("state") == "parked" for b in tree.get("branches") or []):
        # The daemon cuts this text before the reason; only parked branches ask this question.
        return "parked", "parked >24h: keep or drop?"
    if low.startswith("the gate of branch"):  # e.g. "waited 5 h in total ... (the cap is 6 h)"
        return "gate", "gate gave up waiting for the build machine" if "waited" in low else "gate red"
    if re.match(r"node \S+ of branch ", low):  # cut before the verb; show no node id
        return "blocked", "node needs a decision"
    if low.startswith("tree "):
        return "other", "tree needs an answer"
    return "other", trunc(q, 60)


def decision_lines(tree: dict, width: int, limit: int = 3) -> list[str]:
    """One dim line per open decision (`? branch: reason  age`), `limit` of them, then `+N more`."""
    hw = _hw()
    waiting = tree.get("waiting") or []
    out = []
    for w in waiting[:limit]:
        _, reason = classify_question(w.get("question"), tree)
        branch = w.get("branch")
        label = f"{branch}: {reason}" if branch and branch != "root" else reason
        age = fmt_age(w["wait_secs"]) if isinstance(w.get("wait_secs"), (int, float)) else ""
        head = trunc(f"  ? {label}", max(10, width - (len(age) + 2 if age else 0)))
        out.append(f"{hw.DIM}{head}{'  ' + age if age else ''}{hw.RESET}")
    if len(waiting) > limit:
        out.append(f"{hw.DIM}  + {len(waiting) - limit} more{hw.RESET}")
    if not waiting and tree.get("waiting_on_owner"):
        out.append(f"{hw.DIM}  ? waiting on you{hw.RESET}")
    return out


def decision_for(tree: dict, node: dict) -> dict | None:
    """The open decision that names this node, else its branch (a leaf's title is its branch)."""
    waiting = tree.get("waiting") or []
    return (next((w for w in waiting if w.get("node_id") and w.get("node_id") == node.get("id")), None)
            or next((w for w in waiting if w.get("branch") and w.get("branch") == node.get("title")), None))


def has_gate_decision(tree: dict) -> str | None:
    """The branch of the first open decision about a red gate (`last_status` is often unset)."""
    for w in tree.get("waiting") or []:
        if classify_question(w.get("question"), tree)[0] == "gate":
            return str(w.get("branch") or "")
    return None


def waits_on_owner(tree: dict, node: dict) -> bool:
    """A running leaf whose branch is parked, or that a pending question names, is waiting on the
    owner rather than quiet."""
    if node.get("status") != "running" or not is_leaf(node):
        return False
    if any(b.get("name") == node.get("title") and b.get("state") == "parked"
           for b in tree.get("branches") or []):
        return True
    return decision_for(tree, node) is not None


def tree_word(tree: dict, nodes: list[dict]) -> tuple[str, str]:
    """(word, colour name) of the tree state, empty while it is simply running."""
    if tree.get("state") == "finished":
        return "finished", "DIM"
    if not is_active(tree):  # open, every branch at rest: not finished, nobody is working
        return ("parked" if any(b.get("state") == "parked" for b in tree.get("branches") or [])
                else "idle"), "DIM"
    leaves = [n for n in nodes if is_leaf(n)]
    if any(n.get("status") == "failed" for n in leaves):
        return "failed", "RED"
    if any(n.get("status") in ("blocked", "handoff") for n in leaves) and not any(
            n.get("status") == "running" for n in leaves):
        return "blocked", "YELLOW"
    return "", "DIM"


def tree_problem(tree: dict, nodes: list[dict], jobs: list[dict], now: float) -> bool:
    """A failed or blocked leaf, a red gate, or a running leaf quiet for the red threshold."""
    if failing_gate(tree):
        return True
    for n in nodes:
        if not is_leaf(n):
            continue
        if n.get("status") in ("failed", "blocked", "handoff"):
            return True
        if n.get("status") == "running" and not waits_on_owner(tree, n) and not leaf_job(tree, n, jobs):
            age = node_age(n, tree, now)
            if age is not None and age >= STALE_RED_S:
                return True
    return False


def attention_rank(tree: dict, nodes: list[dict], jobs: list[dict], now: float) -> int:
    if is_waiting(tree):
        return 0
    return 1 if tree_problem(tree, nodes, jobs, now) else 2


def order_by_attention(active: list[dict], snap: dict, jobs: list[dict], now: float) -> list[dict]:
    """Waiting on the owner first, then trees with a problem, then the rest; newest first inside
    (waiting trees keep `split_sections` order: longest wait first)."""
    nodes = snap.get("nodes", {})
    return sorted(active, key=lambda t: (attention_rank(t, nodes.get(t["id"], []), jobs, now),
                                         -max_wait(t), -(last_activity(t) or 0)))


def selectable_ids(snap: dict, jobs: list[dict] | None = None, now: float | None = None) -> list[str]:
    """The tree ids the list shows as selectable headers, top to bottom."""
    now = time.time() if now is None else now
    if snap.get("overview") is None:
        return []
    sec = split_sections(snap["overview"], now)
    return [t["id"] for t in sec["waiting"] + order_by_attention(sec["running"], snap, jobs or [], now)]


def collapse_done(nodes: list[dict]) -> tuple[set[str], int]:
    """Ids to hide (done leaves, and orchestrators whose whole subtree is done) and how many
    leaves that hides."""
    by_parent: dict[str | None, list[dict]] = {}
    for n in nodes:
        by_parent.setdefault(n.get("parent_id"), []).append(n)

    def all_done(n) -> bool:
        return n.get("status") == "done" and all(all_done(c) for c in by_parent.get(n["id"], []))

    def subtree(n):
        yield n
        for c in by_parent.get(n["id"], []):
            yield from subtree(c)

    hide: set[str] = set()
    count = 0

    def visit(n) -> None:
        nonlocal count
        if n.get("kind") != "root" and all_done(n):
            for m in subtree(n):
                hide.add(m["id"])
                count += is_leaf(m)
        else:
            for c in by_parent.get(n["id"], []):
                visit(c)

    ids = {n["id"] for n in nodes}
    for n in nodes:
        if n.get("kind") == "root":
            for c in by_parent.get(n["id"], []):
                visit(c)
        elif n.get("parent_id") not in ids:
            visit(n)
    return hide, count


def ordered_rows(nodes: list[dict], hide=frozenset(), tail: list[dict] | None = None) -> list[tuple[dict, str]]:
    """The nodes as (node, connector prefix) in depth-first order under the root. The root node
    itself is the tree header, so it is left out; its children hang from the header. `hide` ids
    are skipped; `tail` nodes close the top level."""
    by_parent: dict[str | None, list[dict]] = {}
    ids = {n["id"] for n in nodes}
    root_ids = {n["id"] for n in nodes if n.get("kind") == "root"}
    for n in nodes:
        if n["id"] in root_ids or n["id"] in hide:
            continue
        parent = n.get("parent_id")
        # A node whose parent is the root (or unknown) hangs from the header.
        by_parent.setdefault(None if parent in root_ids or parent not in ids else parent, []).append(n)
    for kids in by_parent.values():
        kids.sort(key=lambda n: (n.get("created_at") or "", n.get("updated_at") or "", n["id"]))
    by_parent.setdefault(None, []).extend(tail or [])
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


def node_lines(tree: dict, nodes: list[dict], jobs: list[dict], now: float, width: int, *,
               collapse: bool, detail: bool = False) -> list[str]:
    """The node rows of one tree. The list collapses done leaves into one `✓ N done` row and shows
    ctx and the broker job only for running leaves; the detail view shows every node, ctx wherever
    it is known, and a one-line summary (marked for `heavy_watch.fit` to drop first) under a row."""
    hw = _hw()
    hide, hidden = collapse_done(nodes) if collapse else (set(), 0)
    tail = [{"id": DONE_ID, "kind": "leaf", "status": "done", "title": f"{hidden} done",
             "created_at": "￿"}] if hidden else []
    rows = ordered_rows(nodes, hide, tail)
    real = [n for n, _ in rows if n["id"] != DONE_ID]
    tw = min(max((len(str(n.get("title") or n["id"])) for n in real), default=0), 40 if detail else 30)
    orch = any(n.get("kind") == "orchestrator" for n in real)
    waits = {n["id"] for n in real if waits_on_owner(tree, n)}
    shown = lambda n: "waiting" if n["id"] in waits else str(n.get("status") or "")  # noqa: E731
    sw = max((len(shown(n)) for n in real), default=0)
    out = []
    for n, prefix in rows:
        if n["id"] == DONE_ID:
            out.append(f"{hw.DIM}{prefix}✓ {n['title']}{hw.RESET}")
            continue
        status = shown(n)
        colour = {"done": hw.GREEN, "failed": hw.RED, "blocked": hw.YELLOW, "handoff": hw.YELLOW,
                  "waiting": hw.YELLOW, "planned": hw.DIM}.get(status, "")
        job = leaf_job(tree, n, jobs) if status == "running" else None
        age = ""
        if is_leaf(n) and status in ("running", "waiting"):
            secs = node_age(n, tree, now)
            dec = decision_for(tree, n) if status == "waiting" else None
            if dec and isinstance(dec.get("wait_secs"), (int, float)):
                secs = dec["wait_secs"]  # how long it has waited for the owner, not its last write
            if job is None and secs is not None:
                tint = hw.DIM if status == "waiting" else age_colour(secs)
                age = f"{tint}{fmt_age(secs)}{hw.RESET}"
        cells = [hw.pad(trunc(str(n.get("title") or n["id"]), tw), tw)]
        if orch:
            cells.append(hw.pad(f"{hw.DIM}orch{hw.RESET}" if n.get("kind") == "orchestrator" else "", 4))
        cells.append(f"{colour}{hw.pad(status, sw)}{hw.RESET}")
        cells.append(lpad(age, 5))
        extra = []
        if ctx_pct(n) and (detail or status == "running"):
            extra.append(ctx_pct(n))
        if job:
            extra.append(job_text(job))
        out.append((f"{hw.DIM}{prefix}{hw.RESET}{icon(status)} " + "  ".join(cells)
                    + (("  " + "   ".join(extra)) if extra else "")).rstrip())
        if detail and n.get("summary") and not str(n["summary"]).startswith("Closed by the tree driver"):
            cont = prefix[:-2] + ("  " if prefix.endswith("└ ") else "│ ") + "  "
            out.append(f"{hw.RUSTC_MARK}0{hw.RUSTC_MARK}{hw.DIM}"
                       f"{trunc(cont + one_line(n['summary']), width)}{hw.RESET}")
    return out


def fmt_cost(tree: dict) -> str:
    """`$1.23`, `$1.23+` when some runs were not measured (the true cost is higher), empty when
    no run was ever recorded (a bare `$0.00` would claim it was free)."""
    cost = tree.get("cost") or {}
    usd = cost.get("usd")
    if not isinstance(usd, (int, float)) or (not usd and not cost.get("runs")):
        return ""
    return f"${usd:.2f}" + ("+" if cost.get("unmeasured_runs") else "")


def head_cells(tree: dict, nodes: list[dict]) -> dict[str, str]:
    """The header fields of one tree, coloured, for `head_line` to align across trees."""
    hw = _hw()
    word, colour = tree_word(tree, nodes)
    done, total = leaf_stats(tree, nodes)
    bad = failing_gate(tree)
    asked = has_gate_decision(tree)  # a red-gate decision counts even when `last_status` is unset
    if asked is not None and not bad:
        bad = asked or "?"
    gates = [(b.get("gates") or {}) for b in tree.get("branches") or []]
    g_total = sum(int(g.get("total") or 0) for g in gates)
    g_green = sum(int(g.get("green") or 0) for g in gates)
    if bad:
        gate = f"{hw.RED}gate ✗ {bad}{hw.RESET}" if bad != "?" else f"{hw.RED}gate ✗{hw.RESET}"
    else:
        gate = f"{hw.DIM}gates {g_green}/{g_total}{hw.RESET}" if g_total and has_gate_status(tree) else ""
    return {"title": tree_title(tree), "state": f"{getattr(hw, colour)}{word}{hw.RESET}" if word else "",
            "progress": f"{done}/{total}" if total else "",
            "cost": fmt_cost(tree), "gates": gate}


def head_widths(cells: list[dict[str, str]]) -> dict[str, int]:
    hw = _hw()
    return {k: max((hw.visible_len(c[k]) for c in cells), default=0)
            for k in ("title", "state", "progress", "cost", "gates")}


def head_line(cells: dict[str, str], widths: dict[str, int], selected: bool) -> str:
    hw = _hw()
    title = f"{REVERSE}{hw.BOLD}{cells['title']}{hw.RESET}" if selected else f"{hw.BOLD}{cells['title']}{hw.RESET}"
    parts = [hw.pad(title, widths["title"])]
    for key in ("state", "progress"):
        if widths[key]:
            parts.append(hw.pad(cells[key], widths[key]))
    if widths["cost"]:
        parts.append(lpad(cells["cost"], widths["cost"]))
    if widths["gates"]:
        parts.append(hw.pad(cells["gates"], widths["gates"]))
    marker = f"{hw.CYAN}{hw.BOLD}›{hw.RESET}" if selected else "▾"
    return (marker + " " + "  ".join(parts)).rstrip()


def tree_block(tree: dict, nodes: list[dict], jobs: list[dict], now: float, widths: dict[str, int],
               width: int, selected: bool = False, question: bool = True) -> list[str]:
    hw = _hw()
    lines = [head_line(head_cells(tree, nodes), widths, selected)]
    if question:
        lines += decision_lines(tree, width)
    return lines + node_lines(tree, nodes, jobs, now, width, collapse=True)


def finished_line(tree: dict) -> str:
    hw = _hw()
    cost = fmt_cost(tree)
    return f"{hw.DIM}▸ {tree_title(tree)}   finished" + (f"   {cost}" if cost else "") + hw.RESET


def totals_line(running: int, waiting: int, questions: int, finished: int) -> str:
    """`TREES  6 running · 30 waiting on you · 2 finished`, over every tree the daemon reports."""
    hw = _hw()
    ask = f"{waiting} waiting on you" + (f" ({questions} questions)" if questions != waiting else "")
    dot = f" {hw.DIM}·{hw.RESET} "
    return (f"{hw.BOLD}TREES{hw.RESET}  {hw.CYAN}{running} running{hw.RESET}{dot}"
            f"{hw.YELLOW if waiting else hw.DIM}{ask}{hw.RESET}{dot}{hw.DIM}{finished} finished{hw.RESET}")


def tabs(active: str) -> str:
    hw = _hw()
    def tab(key, name):
        text = f"[{key}] {name}"
        return f"{hw.BOLD}{text}{hw.RESET}" if name == active else f"{hw.DIM}{text}{hw.RESET}"
    return tab("b", "broker") + "   " + tab("t", "trees")


def broker_lines(jobs: list[dict]) -> list[str]:
    """The compact broker summary beside a short list: held jobs and what each is doing."""
    hw = _hw()
    out = [f"{hw.BOLD}BROKER{hw.RESET}  jobs {len(jobs)}"]
    out += [f"  {job_text(j)}" for j in jobs[:12]]
    if len(jobs) > 12:
        out.append(f"  {hw.DIM}+{len(jobs) - 12} more{hw.RESET}")
    return out


def render_trees(snap: dict, cols: int, rows: int, jobs: list[dict] | None = None,
                 now: float | None = None, ui: dict | None = None) -> list[str]:
    """One screenful of the trees screen, clipped to `cols` x `rows`. `ui` is the key state
    (`screen`: list or detail, `sel`: a tree id)."""
    hw = _hw()
    now = time.time() if now is None else now
    jobs = jobs or []
    ui = ui or {}
    if ui.get("screen") == "detail" and ui.get("sel"):
        return render_detail(snap, ui["sel"], cols, rows, jobs, now)
    out = [tabs("trees")]
    if snap.get("error"):
        out.append(f"{hw.DIM}{snap['error']}{hw.RESET}")
    trees = snap.get("overview")
    if trees is None:
        if not snap.get("error"):
            out.append(f"{hw.DIM}loading…{hw.RESET}")
    else:
        sec = split_sections(trees, now)
        waiting = sec["waiting"]
        running = order_by_attention(sec["running"], snap, jobs, now)
        questions = sum(len(t.get("waiting") or []) or 1 for t in waiting)
        out.append(totals_line(len(running), len(waiting), questions, sec["finished_all"]))
        node_map = snap.get("nodes", {})
        shown = waiting + running
        widths = head_widths([head_cells(t, node_map.get(t["id"], [])) for t in shown])
        avail = max(1, rows - len(out))
        wide = cols >= WIDE_COLS

        def tree_blocks(width: int) -> list[tuple[list[str], int]]:
            """(lines, trees) per block; a section title rides on the first block of its section."""
            blocks: list[tuple[list[str], int]] = []
            for title, group in ((f"WAITING ON YOU ({len(waiting)})", waiting),
                                 (f"RUNNING ({len(running)})", running)):
                for i, t in enumerate(group):
                    lines = tree_block(t, node_map.get(t["id"], []), jobs, now, widths, width,
                                       t["id"] == ui.get("sel"))
                    blocks.append((([f"{hw.BOLD}{title}{hw.RESET}"] if i == 0 else []) + lines, 1))
            fin = [finished_line(t) for t in sec["finished"]]
            if sec["finished_all"]:
                older = sec["finished_all"] - len(fin)
                fin = [f"{hw.DIM}FINISHED ({sec['finished_all']}){hw.RESET}"] + fin
                if older:
                    fin.append(f"{hw.DIM}  +{older} older{hw.RESET}")
                blocks.append((fin, sec["finished_all"]))
            return blocks

        def take(blocks, cap):
            """Whole blocks that fit `cap` lines, in order (always at least one)."""
            got, used = [], 0
            for i, (lines, _) in enumerate(blocks):
                if got and used + len(lines) > cap:
                    return got, blocks[i:]
                got.append((lines, 1))
                used += len(lines)
            return got, []

        def more_line(rest) -> str:
            return f"{hw.DIM}… {sum(n for _, n in rest)} more trees not shown{hw.RESET}"

        body: list[str] = []
        if wide:
            # Size the question lines to the tree rows, so the broker panel sits right after them.
            rows_w = max((hw.visible_len(l) for t in shown for l in tree_block(
                t, node_map.get(t["id"], []), jobs, now, widths, cols, question=False)), default=0)
            single = tree_blocks(max(40, min(rows_w, cols - 3 - SIDE_COLS)))
        else:
            single = tree_blocks(cols)
        if wide and sum(len(b[0]) for b in single) <= avail:
            left = [line for b in single for line in b[0]]
            lw = min(max((hw.visible_len(l) for l in left), default=0), cols - 3 - SIDE_COLS)
            right = broker_lines(jobs)
            sep = f" {hw.DIM}│{hw.RESET} "
            for i in range(max(len(left), len(right))):
                a_ = hw.clip(left[i], lw) if i < len(left) else ""
                body.append(hw.pad(a_, lw) + sep + (hw.clip(right[i], cols - lw - 3) if i < len(right) else ""))
        elif wide:
            colw = (cols - 3) // 2
            blocks = tree_blocks(colw)
            left_b, rest = take(blocks, avail)
            right_b, rest2 = take([(l, n) for l, n in rest], avail)
            if rest2:  # keep one row of the right column for the note
                right_b, rest2 = take([(l, n) for l, n in rest], avail - 1)
            left = [l for b, _ in left_b for l in b]
            right = [l for b, _ in right_b for l in b] + ([more_line(rest2)] if rest2 else [])
            sep = f" {hw.DIM}│{hw.RESET} "
            for i in range(max(len(left), len(right))):
                a_ = hw.clip(left[i], colw) if i < len(left) else ""
                body.append(hw.pad(a_, colw) + sep + (hw.clip(right[i], colw) if i < len(right) else ""))
        else:
            got, rest = take(single, avail)
            if rest:
                got, rest = take(single, max(1, avail - 1))
            body = [l for b, _ in got for l in b] + ([more_line(rest)] if rest else [])
        out += body
    if len(out) > rows:
        out = out[:rows - 1] + [f"{hw.YELLOW}… {len(out) - rows + 1} more lines: enlarge the terminal{hw.RESET}"]
    return [hw.clip(line, cols) for line in out]


def wrap(text: str, width: int, indent: str = "", limit: int | None = None) -> list[str]:
    import textwrap
    lines = textwrap.wrap(one_line(text), max(10, width - len(indent))) or []
    if limit is not None and len(lines) > limit:
        lines = lines[:limit]
        lines[-1] = trunc(lines[-1] + "…", max(10, width - len(indent)))
    return [indent + l for l in lines]


def render_detail(snap: dict, tree_id: str, cols: int, rows: int, jobs: list[dict],
                  now: float) -> list[str]:
    """One tree full screen: questions in full, branches with their gate state, every node."""
    hw = _hw()
    tree = next((t for t in snap.get("overview") or [] if t.get("id") == tree_id), None)
    if tree is None:
        return [hw.clip(l, cols) for l in [f"{hw.DIM}[Esc] back{hw.RESET}", f"{hw.DIM}tree {tree_id} is gone{hw.RESET}"]]
    det = snap.get("detail")
    live = det if det and det.get("id") == tree_id else None
    nodes = live["nodes"] if live else snap.get("nodes", {}).get(tree_id, [])
    word, colour = tree_word(tree, nodes)
    created = parse_ts(tree.get("created_at"))
    cost = fmt_cost(tree)
    top = [f"{hw.DIM}[Esc] back{hw.RESET}   {hw.BOLD}{tree_title(tree, None)}{hw.RESET}"]
    meta = [str(tree.get("state") or "")]
    if word:
        meta.append(f"{getattr(hw, colour)}{word}{hw.RESET}")
    if cost:
        meta.append(cost)
    if created is not None:
        meta.append(f"created {fmt_age(max(0, now - created))} ago")
    top.append("  ".join(m for m in meta if m))
    goal = (live or {}).get("goal") or tree.get("purpose")
    if goal:
        top += [f"{hw.DIM}{l}{hw.RESET}" for l in wrap(goal, cols, "", 3)]
    lines = top
    waiting = tree.get("waiting") or []
    if waiting:
        lines += ["", f"{hw.YELLOW}WAITING ON YOU ({len(waiting)}){hw.RESET}"]
        for w in waiting:
            age = fmt_age(w["wait_secs"]) if isinstance(w.get("wait_secs"), (int, float)) else ""
            reason = classify_question(w.get("question"), tree)[1]
            lines.append(f"  {hw.BOLD}{w.get('branch') or ''}{hw.RESET}  {reason}  {hw.DIM}{age}{hw.RESET}".rstrip())
            lines += wrap(w.get("question") or "", cols, "    ")
    branches = tree.get("branches") or []
    if branches:
        lines += ["", f"{hw.BOLD}BRANCHES{hw.RESET}"]
        nw = min(30, max(len(str(b.get("name"))) for b in branches))
        sw = max(len(str(b.get("state"))) for b in branches)
        gw = 14 if has_gate_status(tree) else 0
        shown_b = [b for b in branches if b.get("state") != "dropped"]
        for b in shown_b:
            g = b.get("gates") or {}
            status = g.get("last_status")
            gate = f"gates {g.get('green', 0)}/{g.get('total', 0)}" if status else ""
            tail = ""
            if status == "green":
                tail = f"{hw.GREEN}green{hw.RESET}"
            elif status:
                fail = one_line(g.get("last_failure") or status)
                room = max(10, cols - nw - sw - 12)
                tail = f"{hw.RED}✗ {trunc(fail, room)}{hw.RESET}"
            row = (f"  {hw.pad(trunc(str(b.get('name')), nw), nw)}  {hw.pad(str(b.get('state')), sw)}  "
                   f"{hw.DIM}{hw.pad(gate, gw)}{hw.RESET}  {tail}").rstrip()
            lines.append(f"{hw.DIM}{row}{hw.RESET}" if b.get("state") == "merged" else row)
        if len(shown_b) < len(branches):
            lines.append(f"  {hw.DIM}+{len(branches) - len(shown_b)} dropped{hw.RESET}")
    done, total = leaf_stats(tree, nodes)
    lines += ["", f"{hw.BOLD}NODES{hw.RESET}  {hw.DIM}{done}/{total}{hw.RESET}"]
    if not nodes:
        lines.append(f"  {hw.DIM}loading…{hw.RESET}")
    lines += node_lines(tree, nodes, jobs, now, cols, collapse=False, detail=True)
    return [hw.clip(l, cols) for l in hw.fit("\n".join(lines), rows)]


# ------------------------------------------------------------------ key state

def handle_key(state: dict, key: str | None, order: list[str]) -> dict:
    """The next key state for a key. `state` is {screen: list|detail, sel: tree id|None}; `order`
    is the selectable tree ids top to bottom. Pure, so tests drive it without a terminal."""
    screen, sel = state.get("screen", "list"), state.get("sel")
    if sel not in order:
        sel = order[0] if order else None
    if screen == "detail":
        if key in ("esc", "backspace"):
            return {"screen": "list", "sel": sel}
        return {"screen": "detail", "sel": state.get("sel")}
    if key in ("down", "j") and sel is not None:
        sel = order[min(len(order) - 1, order.index(sel) + 1)]
    elif key in ("up", "k") and sel is not None:
        sel = order[max(0, order.index(sel) - 1)]
    elif key == "enter" and sel is not None:
        return {"screen": "detail", "sel": sel}
    return {"screen": "list", "sel": sel}


# ------------------------------------------------------------------ keys

def decode_key(ch: str, nxt, sequences: bool = True) -> str | None:
    """A raw key as a name. Windows arrows come as a prefix ('\x00' or '\xe0') and then 'H'/'P';
    POSIX ones as ESC [ A / ESC [ B (`sequences`); a bare ESC is `esc`. `nxt()` reads the next
    char or None."""
    if ch in ("\x00", "\xe0"):
        return {"H": "up", "P": "down"}.get(nxt() or "")
    if ch == "\x1b":
        if sequences and nxt() == "[":
            return {"A": "up", "B": "down"}.get(nxt() or "")
        return "esc"
    if ch in ("\r", "\n"):
        return "enter"
    if ch in ("\x08", "\x7f"):
        return "backspace"
    return ch.lower()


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
        """One key: a letter (lower case), or `up`, `down`, `enter`, `esc`, `backspace`."""
        if not self.tty:
            return None
        if os.name == "nt":
            import msvcrt
            if msvcrt.kbhit():
                return decode_key(msvcrt.getwch(), lambda: msvcrt.getwch() if msvcrt.kbhit() else None,
                                  sequences=False)
            return None
        import select

        def nxt():
            return sys.stdin.read(1) if select.select([sys.stdin], [], [], 0.05)[0] else None

        if select.select([sys.stdin], [], [], 0)[0]:
            return decode_key(sys.stdin.read(1), nxt)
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

