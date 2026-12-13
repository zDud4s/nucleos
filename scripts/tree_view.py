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
import urllib.parse
import urllib.request
from pathlib import Path

# Set by heavy_watch (`tree_view.HW = <its module>`) so the layout helpers are shared, not copied.
HW = None

DEFAULT_PORT = 8791
POLL_S = 2.0
OVERVIEW_TIMEOUT = 300.0  # the overview is a heavy query (1-3 min with ~800 trees); the screen shows the last answer meanwhile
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

    def _call(self, method: str, path: str, body=None, timeout: float = 1.0):
        data = json.dumps(body).encode("utf-8") if body is not None else None
        for attempt in (0, 1):
            headers = {"Authorization": f"Bearer {self.token()}"} if self.token() else {}
            if data is not None:
                headers["Content-Type"] = "application/json"
            req = urllib.request.Request(self.url + path, data=data, headers=headers, method=method)
            try:
                with urllib.request.urlopen(req, timeout=timeout) as resp:
                    return json.loads(resp.read().decode("utf-8"))
            except urllib.error.HTTPError as exc:
                if exc.code == 401 and attempt == 0 and "NUCLEOS_TOKEN" not in os.environ:
                    self._token = None
                    continue
                raise
        return None

    def get(self, path: str, timeout: float = 1.0):
        return self._call("GET", path, None, timeout)

    def post(self, path: str, body: dict, timeout: float = 30.0):
        """POST a JSON body; the parsed JSON reply. HTTP errors are raised (`HTTPError`)."""
        return self._call("POST", path, body, timeout)

    def reachable(self) -> bool:
        try:
            with urllib.request.urlopen(self.url + "/health", timeout=1.0):
                return True
        except urllib.error.HTTPError:
            return True  # it answered
        except (OSError, ValueError):
            return False


def is_timeout(exc: BaseException) -> bool:
    """True for a socket timeout, bare or wrapped in a URLError."""
    if isinstance(exc, urllib.error.URLError) and not isinstance(exc, urllib.error.HTTPError):
        exc = exc.reason if isinstance(exc.reason, BaseException) else exc
    return isinstance(exc, TimeoutError)


def classify_failure(exc: BaseException, path: str, timeout: float, url: str) -> tuple[str, str]:
    """("slow", message) for a timeout, ("down", message) for anything else."""
    if is_timeout(exc):
        return "slow", f"daemon slow: {path} timed out after {timeout:.0f}s, retrying"
    return "down", f"daemon not reachable at {url} ({type(exc).__name__})"


def status_lines(snap: dict, now: float) -> list[str]:
    """The plain-text status notes above the trees: why there is nothing yet, or why what is
    drawn may be old. Empty when everything is fine."""
    out = []
    error = snap.get("error")
    if error:
        out.append(error)
    if snap.get("overview") is None:
        if snap.get("error_kind") != "down" and (not error or snap.get("error_kind") == "slow"):
            secs = max(0, int(now - (snap.get("started_at") or now)))
            out.append(f"loading trees… (overview takes ~3 min) {secs}s")
    elif error and snap.get("overview_at"):
        out[-1] = f"{error}; showing snapshot from {fmt_age(now - snap['overview_at'])} ago"
    return out


class Poller:
    """Keeps a snapshot fresh from two daemon threads. `snapshot()` is what the screen draws."""

    def __init__(self, client: Client | None = None):
        self.client = client or Client()
        self._lock = threading.Lock()
        self._snap: dict = {"url": self.client.url, "overview": None, "nodes": {}, "detail": None,
                            "error": None, "error_kind": None, "started_at": time.time(),
                            "overview_at": None, "questions": {}}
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
        self.poll_questions(tid)

    def poll_questions(self, tid: str) -> None:
        """The full text of the tree's open decisions (the overview's is shortened with "...").
        Fails open: on any error the previous map stays, and the screen shows the short text."""
        try:
            got = self.client.get(f"/tree-decisions?tree_id={tid}", NODES_TIMEOUT) or {}
            full = {str(d["id"]): str(d["question"]) for d in got["decisions"]
                    if d.get("id") and d.get("question")}
        except (OSError, ValueError, KeyError, TypeError, AttributeError, urllib.error.URLError):
            return
        with self._lock:
            self._snap["questions"] = {**self._snap.get("questions", {}), **full}

    def poll_overview(self) -> None:
        """One overview fetch. A timeout means the daemon is busy ("slow"), not gone; only a
        connection-level failure is "down". Other pollers never touch the error fields."""
        try:
            data = self.client.get("/trees/overview", OVERVIEW_TIMEOUT)
            self._set(overview=list((data or {}).get("trees") or []), overview_at=time.time(),
                      error=None, error_kind=None)
        except (OSError, ValueError, urllib.error.URLError) as exc:
            kind, msg = classify_failure(exc, "/trees/overview", OVERVIEW_TIMEOUT, self.client.url)
            self._set(error=msg, error_kind=kind)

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
    """An open tree with a branch that is really working (building, fixing, ...). A merely `queued`
    branch is not: behind a parked base the daemon refuses its start, so nothing runs."""
    return tree.get("state") != "finished" and any(
        b.get("state") not in TERMINAL_BRANCH and b.get("state") != "queued"
        for b in tree.get("branches") or [])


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


def branch_running(tree: dict) -> bool:
    """Fallback while a tree's nodes are not loaded: an open tree with a branch in a running-like
    state (not at rest, not merely queued)."""
    return tree.get("state") != "finished" and any(
        b.get("state") not in TERMINAL_BRANCH and b.get("state") != "queued"
        for b in tree.get("branches") or [])


def is_running(tree: dict, nodes: list[dict] | None, jobs: list[dict]) -> bool:
    """A leaf is truly working: running, not parked and not named by an open question; or a held
    broker job matches one of its leaves. Without loaded leaves, the branch states decide."""
    if tree.get("state") == "finished":
        return False
    leaves = [n for n in nodes or [] if is_leaf(n)]
    if not leaves:
        return branch_running(tree)
    return any(n.get("status") == "running" and (leaf_job(tree, n, jobs) or not waits_on_owner(tree, n))
               for n in leaves)


def split_sections(trees: list[dict], now: float, running_pred=None) -> dict:
    """The three sections of the list. `running`: trees with a leaf really working (`running_pred`,
    default: the branch-state fallback), newest first; `waiting`: every other tree with an open
    decision, longest wait first; `finished`: every other tree (`finished_all`), of which `finished`
    are the ones active inside the window, newest first. The counts add up to the number of trees."""
    key = lambda t: last_activity(t) or 0  # noqa: E731
    pred = running_pred or branch_running
    run_ids = {t["id"] for t in trees if pred(t)}
    waiting = sorted((t for t in trees if t["id"] not in run_ids and is_waiting(t)),
                     key=lambda t: (-max_wait(t), -key(t)))
    running = sorted((t for t in trees if t["id"] in run_ids), key=key, reverse=True)
    rest = [t for t in trees if t["id"] not in run_ids and not is_waiting(t)]
    recent = sorted((t for t in rest if key(t) >= now - FINISHED_WINDOW_S), key=key, reverse=True)
    return {"waiting": waiting, "running": running, "finished": recent, "finished_all": len(rest)}


def split_trees(trees: list[dict], now: float) -> tuple[list[dict], list[dict]]:
    """(trees with something to do or answer, recently finished trees)."""
    sec = split_sections(trees, now)
    return sec["running"] + sec["waiting"], sec["finished"]


# ------------------------------------------------------------------ drawing

ICONS = {"running": ("●", "CYAN"), "done": ("✓", "GREEN"), "failed": ("✗", "RED"),
         "blocked": ("!", "YELLOW"), "waiting": ("?", "YELLOW"), "handoff": ("!", "YELLOW"), "planned": ("○", "DIM"),
         "dropped": ("–", "DIM")}
STALE_YELLOW_S = 15 * 60  # a running leaf quiet this long turns yellow ...
STALE_RED_S = 45 * 60  # ... and red from here
WIDE_COLS = 160  # from this width the list uses two columns, or a broker summary on the right
SIDE_COLS = 44
COLUMN_MIN_COLS = 90  # each of the two running-tree columns needs at least this many columns
GUTTER_WIDTH = 3  # ` │ ` between the two columns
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


def node_status(tree: dict, node: dict) -> str:
    """The node's status, settled by its branch: a branch that merged is done and one that was
    dropped is neither done nor failed, whatever an earlier attempt of its node ended as. A node
    still running keeps its status."""
    status = str(node.get("status") or "")
    if status == "running" or not is_leaf(node):
        return status
    state = next((b.get("state") for b in tree.get("branches") or []
                  if b.get("name") == node.get("title")), None)
    return "done" if state == "merged" else "dropped" if state == "dropped" else status


def leaf_stats(tree: dict, nodes: list[dict]) -> tuple[int, int]:
    """(done, total) leaves, dropped ones not counted; without loaded nodes, merged branches over
    all branches."""
    leaves = [n for n in nodes if is_leaf(n) and node_status(tree, n) != "dropped"]
    if leaves:
        return sum(1 for n in leaves if node_status(tree, n) == "done"), len(leaves)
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
    if any(node_status(tree, n) == "failed" for n in leaves):
        return "failed", "RED"
    if any(node_status(tree, n) in ("blocked", "handoff") for n in leaves) and not any(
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
        if node_status(tree, n) in ("failed", "blocked", "handoff"):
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


def list_groups(snap: dict, jobs: list[dict], now: float) -> tuple[dict, list[dict], list[dict]]:
    """(sections, running, queue). `running`: trees with a leaf really working, those needing
    attention first; `queue`: the other trees with an open decision, oldest wait first."""
    nodes = snap.get("nodes", {})
    sec = split_sections(snap["overview"], now, lambda t: is_running(t, nodes.get(t["id"]), jobs))
    running = order_by_attention(sec["running"], snap, jobs, now)
    return sec, running, sec["waiting"]


def selectable_ids(snap: dict, jobs: list[dict] | None = None, now: float | None = None) -> list[str]:
    """The tree ids the list can select, top to bottom: running trees, then waiting-only ones."""
    now = time.time() if now is None else now
    if snap.get("overview") is None:
        return []
    _, running, queue = list_groups(snap, jobs or [], now)
    return [t["id"] for t in running + queue]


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
    shown = lambda n: "waiting" if n["id"] in waits else node_status(tree, n)  # noqa: E731
    sw = max((len(shown(n)) for n in real), default=0)
    out = []
    ages: dict[str, str] = {}
    jobs_of: dict[str, dict | None] = {}
    for n in real:
        status = shown(n)
        job = leaf_job(tree, n, jobs) if status == "running" else None
        jobs_of[n["id"]] = job
        age = ""
        if is_leaf(n) and status in ("running", "waiting"):
            secs = node_age(n, tree, now)
            dec = decision_for(tree, n) if status == "waiting" else None
            if dec and isinstance(dec.get("wait_secs"), (int, float)):
                secs = dec["wait_secs"]  # how long it has waited for the owner, not its last write
            if job is None and secs is not None:
                tint = hw.DIM if status == "waiting" else age_colour(secs)
                age = f"{tint}{fmt_age(secs)}{hw.RESET}"
        ages[n["id"]] = age
    aw = max((hw.visible_len(a) for a in ages.values()), default=0)  # 0 when no row shows an age
    for n, prefix in rows:
        if n["id"] == DONE_ID:
            out.append(f"{hw.DIM}{prefix}✓ {n['title']}{hw.RESET}")
            continue
        status = shown(n)
        colour = {"done": hw.GREEN, "failed": hw.RED, "blocked": hw.YELLOW, "handoff": hw.YELLOW,
                  "waiting": hw.YELLOW, "planned": hw.DIM, "dropped": hw.DIM}.get(status, "")
        job = jobs_of[n["id"]]
        age = ages[n["id"]]
        cells = [hw.pad(trunc(str(n.get("title") or n["id"]), tw), tw)]
        if orch:
            cells.append(hw.pad(f"{hw.DIM}orch{hw.RESET}" if n.get("kind") == "orchestrator" else "", 4))
        cells.append(f"{colour}{hw.pad(status, sw)}{hw.RESET}")
        if aw:
            cells.append(lpad(age, aw))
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


TALLY_BUCKETS = (("parked", "parked >24h"), ("gate", "gate red"), ("blocked", "blocked"),
                 ("merge", "merge failed"))


def reason_tally(trees: list[dict]) -> str:
    """`parked >24h 61 · gate red 30 · ...`: every open question of `trees` counted by the kind
    `classify_question` gives it; kinds outside the named buckets count as `other`."""
    counts: dict[str, int] = {}
    named = {k for k, _ in TALLY_BUCKETS}
    for t in trees:
        qs = t.get("waiting") or []
        if not qs:
            counts["other"] = counts.get("other", 0) + 1
        for w in qs:
            kind = classify_question(w.get("question"), t)[0]
            kind = kind if kind in named else "other"
            counts[kind] = counts.get(kind, 0) + 1
    labels = list(TALLY_BUCKETS) + [("other", "other")]
    return " · ".join(f"{label} {counts[k]}" for k, label in labels if counts.get(k))


def oldest_decision(tree: dict) -> dict | None:
    waits = tree.get("waiting") or []
    return max(waits, key=lambda w: w["wait_secs"] if isinstance(w.get("wait_secs"), (int, float)) else -1,
               default=None)


def waiting_cells(tree: dict) -> dict[str, str]:
    hw = _hw()
    done, total = leaf_stats(tree, [])
    red = failing_gate(tree) or has_gate_decision(tree) is not None
    return {"title": tree_title(tree), "progress": f"{done}/{total}" if total else "",
            "cost": fmt_cost(tree), "gate": f"{hw.RED}gate ✗{hw.RESET}" if red else ""}


def waiting_row(tree: dict, cells: dict[str, str], widths: dict[str, int], selected: bool,
                width: int) -> str:
    """One line per waiting tree: `? title  progress  cost  gate ✗  reason  age  +N more`, the reason
    and age of its oldest open decision, N the other open questions."""
    hw = _hw()
    old = oldest_decision(tree)
    reason = classify_question(old.get("question"), tree)[1] if old else "waiting on you"
    age = fmt_age(old["wait_secs"]) if old and isinstance(old.get("wait_secs"), (int, float)) else ""
    more = len(tree.get("waiting") or []) - 1
    tail = ("  " + age if age else "") + (f"  +{more} more" if more > 0 else "")
    title = f"{REVERSE}{hw.BOLD}{cells['title']}{hw.RESET}" if selected else f"{hw.BOLD}{cells['title']}{hw.RESET}"
    parts = [hw.pad(title, widths["title"])]
    if widths["progress"]:
        parts.append(hw.pad(cells["progress"], widths["progress"]))
    if widths["cost"]:
        parts.append(lpad(cells["cost"], widths["cost"]))
    if widths["gate"]:
        parts.append(hw.pad(cells["gate"], widths["gate"]))
    marker = f"{hw.CYAN}{hw.BOLD}›{hw.RESET}" if selected else f"{hw.YELLOW}?{hw.RESET}"
    prefix = marker + " " + "  ".join(parts)
    room = max(12, width - hw.visible_len(prefix) - 2 - len(tail))
    return f"{prefix}  {hw.DIM}{trunc(reason, room)}{tail}{hw.RESET}"


def totals_line(running: int, waiting: int, finished: int, questions: int) -> str:
    """`TREES 840  ·  5 running  ·  112 waiting on you  ·  723 finished  ·  209 open questions`.
    The three tree counts add up to the total."""
    hw = _hw()
    total = running + waiting + finished
    dot = f"  {hw.DIM}·{hw.RESET}  "
    return (f"{hw.BOLD}TREES {total}{hw.RESET}{dot}{hw.CYAN}{running} running{hw.RESET}{dot}"
            f"{hw.YELLOW if waiting else hw.DIM}{waiting} waiting on you{hw.RESET}{dot}"
            f"{hw.DIM}{finished} finished{hw.RESET}{dot}"
            f"{hw.YELLOW if questions else hw.DIM}{questions} open questions{hw.RESET}")


def hidden_note(kinds: list[str], weights: list[int], tail: str) -> str:
    """`… 101 waiting · 719 finished below`: what a scroll cut hides, by kind."""
    count: dict[str, int] = {}
    for k, w in zip(kinds, weights):
        if w:
            count[k] = count.get(k, 0) + w
    parts = [f"{count[k]} {k}" for k in ("running", "waiting", "finished") if count.get(k)]
    return "… " + " · ".join(parts) + " " + tail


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


def two_up(pinned: list[tuple[str, int, str | None]], col_w: int) -> list[tuple[str, int, str | None]]:
    """Lay the pinned running section out in two columns. The first line is the section title and
    stays full width; the tree blocks (a block starts at a line carrying a tree id) are never split:
    the left column takes whole blocks in order, the right column the rest, and the cut is the one
    that makes the taller column shortest."""
    hw = _hw()
    blocks: list[list[str]] = []
    for text, _, tid in pinned[1:]:
        if tid is not None or not blocks:
            blocks.append([])
        blocks[-1].append(text)
    sizes = [len(b) for b in blocks]
    cut = min(range(len(blocks) + 1), key=lambda k: (max(sum(sizes[:k]), sum(sizes[k:])), k))
    left = [l for b in blocks[:cut] for l in b]
    right = [l for b in blocks[cut:] for l in b]
    sep = f" {hw.DIM}│{hw.RESET} "
    out = [pinned[0]]
    for i in range(max(len(left), len(right))):
        a_ = hw.clip(left[i], col_w) if i < len(left) else ""
        b_ = hw.clip(right[i], col_w) if i < len(right) else ""
        out.append(((hw.pad(a_, col_w) + sep + b_).rstrip(), 0, None))
    return out


KEY_HINT = "↑↓ select · Enter detail · Esc back · b broker · q quit"
HINT_MIN_ROWS = 10


def render_trees(snap: dict, cols: int, rows: int, jobs: list[dict] | None = None,
                 now: float | None = None, ui: dict | None = None) -> list[str]:
    """One screenful of the trees screen, clipped to `cols` x `rows`. `ui` is the key state
    (`screen`: list or detail, `sel`: a tree id)."""
    hw = _hw()
    now = time.time() if now is None else now
    jobs = jobs or []
    ui = ui or {}
    if ui.get("screen") == "detail" and ui.get("sel"):
        return render_detail(snap, ui["sel"], cols, rows, jobs, now, ui)
    out = [tabs("trees")]
    out.extend(f"{hw.DIM}{l}{hw.RESET}" for l in status_lines(snap, now))
    trees = snap.get("overview")
    if trees is not None:
        sec, running, queue = list_groups(snap, jobs, now)
        waiting = queue + [t for t in running if is_waiting(t)]  # the tally counts every open question
        questions = sum(len(t.get("waiting") or []) or 1 for t in waiting)
        out.append(totals_line(len(running), len(queue), sec["finished_all"], questions))
        node_map = snap.get("nodes", {})
        widths = head_widths([head_cells(t, node_map.get(t["id"], [])) for t in running])
        wcells = {t["id"]: waiting_cells(t) for t in queue}
        wwidths = {k: max((hw.visible_len(c[k]) for c in wcells.values()), default=0)
                   for k in ("title", "progress", "cost", "gate")}
        avail = max(1, rows - len(out))
        wide = cols >= WIDE_COLS
        sel = ui.get("sel")

        pk: list[str] = []  # the kind of each pinned / scrolling line, for the scroll notes
        rk: list[str] = []

        def build(width: int, block_w: int | None = None):
            """(pinned, rest): lines as (text, weight in trees, tree id of a selectable head), the
            running trees first and always whole, then the part that scrolls. `block_w` is the width
            of a running tree block when it is narrower than the screen (two columns)."""
            pinned, rest = [], []
            pk.clear()
            rk.clear()
            for i, t in enumerate(running):
                lines = tree_block(t, node_map.get(t["id"], []), jobs, now, widths, block_w or width,
                                   t["id"] == sel)
                if i == 0:
                    pinned.append((f"{hw.BOLD}RUNNING ({len(running)}){hw.RESET}", 0, None))
                pinned += [(l, 1 if j == 0 else 0, t["id"] if j == 0 else None) for j, l in enumerate(lines)]
                pk.extend(["running"] * (len(pinned) - len(pk)))
            if queue:
                rest.append((f"{hw.BOLD}WAITING ON YOU ({len(queue)}){hw.RESET}", 0, None))
                rest.append((f"{hw.DIM}{reason_tally(waiting)}{hw.RESET}", 0, None))
                for t in queue:
                    rest.append((waiting_row(t, wcells[t["id"]], wwidths, t["id"] == sel, width), 1, t["id"]))
                rk.extend(["waiting"] * len(rest))
            if sec["finished_all"]:
                fin = sec["finished"]
                older = sec["finished_all"] - len(fin)
                rest.append((f"{hw.DIM}FINISHED ({sec['finished_all']}){hw.RESET}", 0, None))
                rest += [(finished_line(t), 1, None) for t in fin]
                if older:
                    rest.append((f"{hw.DIM}  +{older} older{hw.RESET}", older, None))
                rk.extend(["finished"] * (len(rest) - len(rk)))
            return pinned, rest

        body: list[str] = []
        side = cols - 3 - SIDE_COLS
        two = len(running) >= 2 and cols >= 2 * COLUMN_MIN_COLS + GUTTER_WIDTH
        if two:  # the running trees side by side; the other sections stay full width
            col_w = (cols - GUTTER_WIDTH) // 2
            pinned, rest = build(cols, col_w)
            pinned = two_up(pinned, col_w)
            two = len(pinned) <= avail - 4  # else single column, where the running trees scroll too
        if two:
            pass
        elif wide:  # size the question lines to the tree rows, so the broker panel sits right after them
            rows_w = max((hw.visible_len(l) for t in running for l in tree_block(
                t, node_map.get(t["id"], []), jobs, now, widths, cols, question=False)), default=0)
            pinned, rest = build(max(40, min(rows_w, side)))
        else:
            pinned, rest = build(cols)
        if wide and not two and len(pinned) + len(rest) <= avail:
            left = [l for l, _, _ in pinned + rest]
            lw = min(max((hw.visible_len(l) for l in left), default=0), side)
            right = broker_lines(jobs)
            sep = f" {hw.DIM}│{hw.RESET} "
            for i in range(max(len(left), len(right))):
                a_ = hw.clip(left[i], lw) if i < len(left) else ""
                body.append(hw.pad(a_, lw) + sep + (hw.clip(right[i], cols - lw - 3) if i < len(right) else ""))
        else:
            if wide and not two:
                pinned, rest = build(cols)
            if not two and len(pinned) > avail - 4:  # no room to pin the running trees: everything scrolls
                pinned, rest = [], pinned + rest
                rk[:] = pk + rk
            body = [l for l, _, _ in pinned]
            room = avail - len(pinned)
            if len(rest) <= room:
                body += [l for l, _, _ in rest]
            else:
                h = max(1, room - 2)  # two rows kept for the above / below notes
                ids = [i for _, _, i in rest]
                first = next((k for k, i in enumerate(ids) if i), 0)
                top = max(0, min(int(ui.get("top") or 0), len(rest) - h))
                if sel not in ids:
                    top = 0  # the selection is a running tree: show the section from its title
                else:
                    at = ids.index(sel)
                    if at < top:
                        top = 0 if at <= first else at
                    elif at >= top + h:
                        top = at - h + 1
                if top == 0:
                    h = room - 1  # no note above: the row goes to the list
                elif top + h >= len(rest):
                    h = room - 1
                    top = max(0, len(rest) - h)
                ui["top"], ui["page"] = top, h
                wts = [w for _, w, _ in rest]
                above = hidden_note(rk[:top], wts[:top], "above")
                below = hidden_note(rk[top + h:], wts[top + h:], "below")
                if above != "…  above":
                    body.append(f"{hw.DIM}{above}{hw.RESET}")
                body += [l for l, _, _ in rest[top:top + h]]
                if below != "…  below":
                    body.append(f"{hw.DIM}{below}{hw.RESET}")
        out += body
    if len(out) > rows:
        out = out[:rows - 1] + [f"{hw.YELLOW}… {len(out) - rows + 1} more lines: enlarge the terminal{hw.RESET}"]
    elif trees is not None and len(out) < rows and rows >= HINT_MIN_ROWS:
        out += [f"{hw.DIM}{KEY_HINT}{hw.RESET}"]  # dropped when space is tight
    return [hw.clip(line, cols) for line in out]


def wrap_keep_lines(text: str, width: int, indent: str = "") -> list[str]:
    """Wrap each original line on its own (option lists stay one per line); no line limit."""
    import textwrap
    out = []
    for raw in str(text or "").splitlines() or [""]:
        out += textwrap.wrap(raw.strip(), max(10, width - len(indent))) or []
    return [indent + l for l in out]


def with_full_questions(tree: dict | None, snap: dict) -> dict | None:
    """The overview entry with each waiting question replaced by its full text (by decision id)."""
    full = snap.get("questions") or {}
    if not tree or not full:
        return tree
    waiting = [{**w, "question": full.get(str(w.get("decision_id")), w.get("question"))}
               for w in tree.get("waiting") or []]
    return {**tree, "waiting": waiting}


def wrap(text: str, width: int, indent: str = "", limit: int | None = None) -> list[str]:
    import textwrap
    lines = textwrap.wrap(one_line(text), max(10, width - len(indent))) or []
    if limit is not None and len(lines) > limit:
        lines = lines[:limit]
        lines[-1] = trunc(lines[-1] + "…", max(10, width - len(indent)))
    return [indent + l for l in lines]


def detail_hint(ui: dict, qs: list[dict]) -> list[str]:
    """The last lines of the detail screen: the prompt of the current mode, else the notice and
    the keys that work now."""
    hw = _hw()
    mode = ui.get("mode")
    if mode == "text":
        return [f"answer: {ui.get('text') or ''}█", f"{hw.DIM}Enter submit · Esc cancel{hw.RESET}"]
    if mode == "pick":
        return [f"{hw.DIM}↑↓ or 1-9 choose · Enter pick · Esc cancel{hw.RESET}"]
    if mode == "confirm":
        c = ui.get("confirm") or {}
        q = trunc(one_line(c.get("question")), 60)
        if c.get("drop"):
            return [f"{hw.YELLOW}drop branch {c.get('branch') or '?'} for {q}? y/n{hw.RESET}"]
        return [f"{hw.YELLOW}answer \"{trunc(one_line(c.get('answer')), 60)}\" to {q}? y/n{hw.RESET}"]
    keys = ["[Esc] back"]
    if qs:
        keys = ["↑↓ question", "a answer", "d drop", "Esc back"]
    out = [f"{hw.DIM}{' · '.join(keys)} · q quit{hw.RESET}"]
    if ui.get("notice"):
        out.insert(0, str(ui["notice"]))
    return out


def render_detail(snap: dict, tree_id: str, cols: int, rows: int, jobs: list[dict],
                  now: float, ui: dict | None = None) -> list[str]:
    """One tree full screen: questions in full, branches with their gate state, every node."""
    hw = _hw()
    tree = next((t for t in snap.get("overview") or [] if t.get("id") == tree_id), None)
    if tree is None:
        return [hw.clip(l, cols) for l in [f"{hw.DIM}[Esc] back{hw.RESET}", f"{hw.DIM}tree {tree_id} is gone{hw.RESET}"]]
    tree = with_full_questions(tree, snap)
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
        top += [f"{hw.DIM}{l}{hw.RESET}" for l in wrap(goal, cols, "", max(3, rows // 4))]
    lines = top
    ui = ui or {}
    done = set(ui.get("done") or ())
    qs = questions_of(tree, done)
    cur = next((q["id"] for q in qs if q["id"] == ui.get("qsel")), qs[0]["id"] if qs else None)
    waiting = tree.get("waiting") or []
    if waiting:
        lines += ["", f"{hw.YELLOW}WAITING ON YOU ({len(waiting) - len(done & {str(w.get('decision_id')) for w in waiting})}){hw.RESET}"]
        for w in waiting:
            age = fmt_age(w["wait_secs"]) if isinstance(w.get("wait_secs"), (int, float)) else ""
            reason = classify_question(w.get("question"), tree)[1]
            did = str(w.get("decision_id") or "")
            mark = "› " if did and did == cur else "  "
            tail = f"  {hw.GREEN}answered{hw.RESET}" if did in done else ""
            lines.append(f"{mark}{hw.BOLD}{w.get('branch') or ''}{hw.RESET}  {reason}  {hw.DIM}{age}{hw.RESET}{tail}".rstrip())
            lines += wrap_keep_lines(w.get("question") or "", cols, "    ")
            if ui.get("mode") == "pick" and did == cur:
                pick = ui.get("pick") or {}
                opts = list(pick.get("options") or []) + ["type an answer…"]
                for n, o in enumerate(opts):
                    sel_ = n == int(pick.get("i") or 0)
                    num = f"{n + 1}" if n < len(opts) - 1 else "·"
                    lines.append(f"    {'›' if sel_ else ' '} {num} {trunc(o, max(10, cols - 10))}")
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
    hint = detail_hint(ui, qs) if rows >= HINT_MIN_ROWS - 4 else []
    body = hw.fit("\n".join(lines), max(1, rows - len(hint)))
    return [hw.clip(l, cols) for l in body + hint]


# ------------------------------------------------------------------ key state

ACTION_KEYS = ("qsel", "mode", "text", "pick", "confirm", "act")
OPTION_RE = re.compile(r"^\s*(?:[-*\u2022]\s*)?(?:\(?([0-9]{1,2}|[A-Za-z])[.):]|\[([0-9A-Za-z])\])\s+(\S.*)$")


def parse_options(question) -> list[str]:
    """The choices a question lists on lines of their own (`1) x`, `A. x`, `(b) x`, `[c] x`), each
    as `<marker>) <text>`. The daemon takes free text only, so an answer is that text; fewer than
    two lines like this is no choice list."""
    out = []
    for line in str(question or "").splitlines():
        m = OPTION_RE.match(line)
        if m:
            out.append(f"{m.group(1) or m.group(2)}) {m.group(3).strip()}")
    return out if len(out) >= 2 else []


def questions_of(tree: dict | None, done=()) -> list[dict]:
    """The open questions of a tree overview entry that can be answered (they carry a decision id)."""
    out = []
    for w in (tree or {}).get("waiting") or []:
        did = w.get("decision_id")
        if did and str(did) not in done:
            out.append({"id": str(did), "branch": w.get("branch") or "", "question": w.get("question") or ""})
    return out


def _clear_action(state: dict) -> dict:
    return {k: v for k, v in state.items() if k not in ACTION_KEYS}


def _detail_action_key(state: dict, key: str | None, qs: list[dict]) -> dict:
    """Detail-screen keys with questions: select one, `a` answer (pick an option or type text),
    `d` drop the parked branch, y/n on the confirmation. A finished confirmation leaves the
    request in `act` for the caller to send; nothing here touches the network."""
    state = {k: v for k, v in state.items() if k != "act"}
    mode = state.get("mode")
    by_id = {q["id"]: q for q in qs}
    cur = by_id.get(state.get("qsel")) or (qs[0] if qs else None)

    def cancel(note: str | None = None) -> dict:
        out = _clear_action(state)
        if note:
            out["notice"] = note
        else:
            out.pop("notice", None)
        return out

    def confirm(q: dict, answer: str, drop: bool = False) -> dict:
        return {**state, "mode": "confirm", "qsel": q["id"], "notice": None,
                "confirm": {"id": q["id"], "answer": answer, "drop": drop,
                            "branch": q["branch"], "question": q["question"]}}

    if mode == "text":
        if key == "esc":
            return cancel()
        if key == "enter":
            text = str(state.get("text") or "").strip()
            return confirm(cur, text) if text and cur else state
        if key == "backspace":
            return {**state, "text": str(state.get("text") or "")[:-1]}
        if isinstance(key, str) and len(key) == 1 and key.isprintable():
            return {**state, "text": str(state.get("text") or "") + key}
        return state
    if mode == "pick":
        opts = list(state.get("pick", {}).get("options") or [])
        i = int(state.get("pick", {}).get("i") or 0)
        if key == "esc":
            return cancel()
        if key in ("down", "j"):
            i = min(len(opts), i + 1)
        elif key in ("up", "k"):
            i = max(0, i - 1)
        elif isinstance(key, str) and key.isdigit() and 1 <= int(key) <= len(opts) and cur:
            return confirm(cur, opts[int(key) - 1])
        elif key == "enter" and cur:
            if i >= len(opts):
                return {**_clear_action(state), "mode": "text", "text": "", "qsel": cur["id"]}
            return confirm(cur, opts[i])
        return {**state, "pick": {"options": opts, "i": i}}
    if mode == "confirm":
        c = state.get("confirm") or {}
        if key == "y":
            return {**_clear_action(state), "act": {"kind": "answer", **c}, "qsel": c.get("id")}
        if key in ("n", "esc"):
            return cancel("cancelled")
        return state
    if key in ("esc", "backspace"):
        return {**_clear_action(state), "screen": "list", "notice": None}
    if not qs:
        return state
    if key in ("down", "j", "up", "k"):
        ids = [q["id"] for q in qs]
        at = ids.index(cur["id"]) if cur else 0
        at = min(len(ids) - 1, at + 1) if key in ("down", "j") else max(0, at - 1)
        return {**state, "qsel": ids[at], "notice": None}
    if key == "a" and cur:
        opts = parse_options(cur["question"])
        if opts:
            return {**state, "mode": "pick", "qsel": cur["id"], "notice": None, "pick": {"options": opts, "i": 0}}
        return {**state, "mode": "text", "qsel": cur["id"], "notice": None, "text": ""}
    if key == "d" and cur:
        return confirm(cur, "", drop=True)
    return state


def _handle_key(state: dict, key: str | None, order: list[str], tree: dict | None = None) -> dict:
    """The next key state for a key. `state` is {screen: list|detail, sel: tree id|None}; `order`
    is the selectable tree ids top to bottom; `tree` is the overview entry of the open tree, whose
    questions the detail screen can answer. Pure, so tests drive it without a terminal."""
    screen, sel = state.get("screen", "list"), state.get("sel")
    if sel not in order:
        sel = order[0] if order else None
    if screen == "detail":
        qs = questions_of(tree, state.get("done") or ())
        if qs or state.get("mode"):
            out = _detail_action_key(state, key, qs)
            if out.get("screen") == "list":
                return {**out, "screen": "list", "sel": sel}
            return {**out, "screen": "detail", "sel": state.get("sel")}
        if key in ("esc", "backspace"):
            return {**_clear_action(state), "screen": "list", "sel": sel}
        return {**state, "screen": "detail", "sel": state.get("sel")}
    if key in ("down", "j") and sel is not None:
        sel = order[min(len(order) - 1, order.index(sel) + 1)]
    elif key in ("up", "k") and sel is not None:
        sel = order[max(0, order.index(sel) - 1)]
    elif key in ("pgdn", "pgup") and sel is not None:
        step = max(1, int(state.get("page") or 10))
        sel = order[max(0, min(len(order) - 1, order.index(sel) + (step if key == "pgdn" else -step)))]
    elif key == "enter" and sel is not None:
        return {**state, "screen": "detail", "sel": sel}
    return {**state, "screen": "list", "sel": sel}


def nearest_sel(sel: str | None, was: list[str], order: list[str]) -> str | None:
    """`sel` if it is still listed; else the closest survivor of the previous list (the next one
    below it, or the one above when it was last); the first row only when nothing is known."""
    if sel in order:
        return sel
    if sel in was:
        i = was.index(sel)
        gone = set(was) - set(order)
        for cand in was[i + 1:] + was[:i][::-1]:
            if cand not in gone:
                return cand
    return order[0] if order else None


def handle_key(state: dict, key: str | None, order: list[str], tree: dict | None = None) -> dict:
    """`_handle_key`, with the selection kept when its row vanishes: it moves to the neighbour it
    had in the previous list (`_order`, remembered in the state), not to the top."""
    sel = state.get("sel")
    if sel is not None and sel not in order and state.get("screen", "list") != "detail":
        near = nearest_sel(sel, list(state.get("_order") or ()), order)
        if near != sel:
            state = {**state, "sel": near}
    out = _handle_key(state, key, order, tree)
    return {**out, "_order": list(order)}


def text_mode(ui: dict) -> bool:
    """True while a typed answer is being entered: every printable key is text, none is a command."""
    return ui.get("mode") == "text"


def error_text(exc: BaseException) -> str:
    """The daemon's own message of an HTTP error (`{"error": ...}`), else the status line."""
    if isinstance(exc, urllib.error.HTTPError):
        try:
            body = json.loads(exc.read().decode("utf-8"))
            msg = body.get("error") if isinstance(body, dict) else None
        except (OSError, ValueError):
            msg = None
        return f"daemon refused ({exc.code}): {msg or exc.reason}"
    if is_timeout(exc):
        return "daemon slow: the request timed out, check the tree before retrying"
    return f"daemon not reachable ({type(exc).__name__}: {exc})"


def perform(client, act: dict) -> tuple[bool, str]:
    """Send a confirmed action: `POST /tree-decisions/{id}/answer` with {answer, drop}
    (core/src/tree_job/decision_tools.rs). Returns (ok, the daemon's reply or error as one line)."""
    body: dict = {"answer": act.get("answer") or ""}
    if act.get("drop"):
        body["drop"] = True
    try:
        out = client.post(f"/tree-decisions/{urllib.parse.quote(str(act['id']), safe='')}/answer", body)
    except Exception as exc:  # shown to the owner, never fatal to the screen
        return False, error_text(exc)
    out = out if isinstance(out, dict) else {}
    msg = "dropped the branch" if act.get("drop") else "answered"
    if out.get("relaunched"):
        msg += f"; relaunched {one_line(out['relaunched'])}"
    if out.get("note"):
        msg += f". {one_line(out['note'])}"
    return True, msg


# ------------------------------------------------------------------ keys

def decode_key(ch: str, nxt, sequences: bool = True, keep_case: bool = False, ext=None) -> str | None:
    """A raw key as a name. Windows console arrows come as a prefix (NUL or 0xE0) and then
    'H'/'P'; a VT terminal (POSIX, or Windows under ConPTY) sends ESC [ A / ESC O A (`sequences`);
    a bare ESC is `esc`. `nxt()` reads the next char or None (it waits a few ms). `keep_case`
    (typing an answer) keeps a letter as typed instead of lower case."""
    if ch in ("\x00", "\xe0"):
        return {"H": "up", "P": "down", "I": "pgup", "Q": "pgdn"}.get(nxt() or "")
    if ch == "\x1b":
        if not sequences:
            return "esc"
        c = nxt()
        if c is None:
            return "esc"
        if c == "O":  # application cursor keys: ESC O A
            return {"A": "up", "B": "down"}.get(nxt() or "")
        if c != "[":
            return "esc"
        params = ""
        for _ in range(8):  # ESC [ <params> <final byte 0x40-0x7e>
            c = nxt()
            if c is None:
                return None
            if "@" <= c <= "~":
                if c == "~":
                    return {"5": "pgup", "6": "pgdn"}.get(params.split(";")[0])
                return {"A": "up", "B": "down"}.get(c)
            params += c
        return None
    if ch in ("\r", "\n"):
        return "enter"
    if ch in ("\x08", "\x7f"):
        return "backspace"
    return ch if keep_case else ch.lower()


# Windows console input: ReadConsoleInputW gives every key as a record (virtual-key code, char,
# key-down flag, repeat count), so an arrow needs no prefix byte and no timing, unlike
# msvcrt.getwch (a prefix 0xE0 followed by 'H' was read as two keys, the second as a letter).
_VK_KEYS = {0x26: "up", 0x28: "down", 0x21: "pgup", 0x22: "pgdn", 0x0D: "enter",
            0x1B: "esc", 0x08: "backspace"}


def record_keys(key_down: bool, vk: int, char: str, repeat: int, keep_case: bool = False) -> list[str]:
    """The key names one KEY_EVENT record stands for ([] for a key-up, a modifier, or nothing)."""
    if not key_down:
        return []
    name = _VK_KEYS.get(vk)
    if name is None:
        if not char or char == "\x00" or ord(char) < 0x20:
            return []
        name = char if keep_case else char.lower()
    return [name] * max(1, repeat)


class _WinConsole:
    """stdin console handle + ctypes structures. `ok` is False when stdin is not a console."""

    def __init__(self):
        import ctypes
        from ctypes import wintypes
        self.ct = ctypes
        self.wt = wintypes

        class KeyEvent(ctypes.Structure):
            _fields_ = [("bKeyDown", wintypes.BOOL), ("wRepeatCount", wintypes.WORD),
                        ("wVirtualKeyCode", wintypes.WORD), ("wVirtualScanCode", wintypes.WORD),
                        ("uChar", wintypes.WCHAR), ("dwControlKeyState", wintypes.DWORD)]

        class Event(ctypes.Union):
            _fields_ = [("KeyEvent", KeyEvent), ("pad", ctypes.c_byte * 16)]

        class InputRecord(ctypes.Structure):
            _fields_ = [("EventType", wintypes.WORD), ("Event", Event)]

        self.InputRecord = InputRecord
        k32 = ctypes.WinDLL("kernel32", use_last_error=True)
        k32.GetStdHandle.restype = wintypes.HANDLE
        k32.WaitForSingleObject.argtypes = [wintypes.HANDLE, wintypes.DWORD]
        k32.WaitForSingleObject.restype = wintypes.DWORD
        k32.GetNumberOfConsoleInputEvents.argtypes = [wintypes.HANDLE, ctypes.POINTER(wintypes.DWORD)]
        k32.ReadConsoleInputW.argtypes = [wintypes.HANDLE, ctypes.POINTER(InputRecord), wintypes.DWORD,
                                          ctypes.POINTER(wintypes.DWORD)]
        k32.GetConsoleMode.argtypes = [wintypes.HANDLE, ctypes.POINTER(wintypes.DWORD)]
        self.k32 = k32
        self.handle = k32.GetStdHandle(-10)
        mode = wintypes.DWORD()
        self.ok = bool(self.handle) and bool(k32.GetConsoleMode(self.handle, ctypes.byref(mode)))

    def wait(self, timeout_ms: int) -> bool:
        return self.k32.WaitForSingleObject(self.handle, timeout_ms) == 0

    def pending(self) -> list[tuple[bool, int, str, int]]:
        """Every KEY_EVENT queued now as (down, vk, char, repeat); other events are consumed."""
        ct, wt = self.ct, self.wt
        n = wt.DWORD()
        if not self.k32.GetNumberOfConsoleInputEvents(self.handle, ct.byref(n)) or n.value == 0:
            return []
        buf = (self.InputRecord * n.value)()
        got = wt.DWORD()
        if not self.k32.ReadConsoleInputW(self.handle, buf, n.value, ct.byref(got)):
            return []
        out = []
        for rec in buf[:got.value]:
            if rec.EventType == 1:  # KEY_EVENT
                ke = rec.Event.KeyEvent
                out.append((bool(ke.bKeyDown), ke.wVirtualKeyCode, ke.uChar, ke.wRepeatCount))
        return out


class Keys:
    """Non-blocking single-key reads. Without a TTY on stdin every read is None.
    `HEAVY_WATCH_KEYLOG=<path>` appends every raw char and every decoded key to that file."""

    ESC_WAIT = 0.05  # how long a lone ESC waits for the rest of a sequence

    def __init__(self):
        self.tty = False
        self.keep_case = False  # set while a text answer is typed
        self._old = None
        self._win = None
        self._log_path = os.environ.get("HEAVY_WATCH_KEYLOG")

    def log(self, text: str) -> None:
        if not self._log_path:
            return
        try:
            Path(self._log_path).parent.mkdir(parents=True, exist_ok=True)
            with open(self._log_path, "a", encoding="utf-8") as f:
                f.write(f"{time.strftime('%H:%M:%S')} {text}\n")
        except OSError:
            pass

    def __enter__(self):
        try:
            self.tty = sys.stdin.isatty()
        except (AttributeError, ValueError):
            self.tty = False
        # A first line even when no key follows: a missing file then means the keylog never ran
        # (another checkout, the variable not set in that shell), an empty one cannot happen.
        self.log(f"start tty={self.tty} os={os.name}")
        if self.tty and os.name == "nt":
            try:
                win = _WinConsole()
                self._win = win if win.ok else None
            except (ImportError, AttributeError, OSError):
                self._win = None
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

    def _getch(self, timeout: float = 0.0, after_prefix: bool = False) -> str | None:
        """The next raw char, waiting up to `timeout`; None when nothing is pending.
        `after_prefix`: the char after a Windows NUL/0xE0 prefix. msvcrt keeps that scan code
        internally, so `kbhit()` is False although `getwch()` returns it at once (measured with
        injected console input): it is read without asking."""
        if after_prefix and os.name == "nt":
            import msvcrt
            ch = msvcrt.getwch()
            self.log(f"raw {ch!r}")
            return ch
        end = time.time() + timeout
        while True:
            if os.name == "nt":
                import msvcrt
                ch = msvcrt.getwch() if msvcrt.kbhit() else None
            else:
                import select
                ch = sys.stdin.read(1) if select.select([sys.stdin], [], [], 0)[0] else None
            if ch is not None:
                self.log(f"raw {ch!r}")
                return ch
            if time.time() >= end:
                return None
            time.sleep(0.002)

    def _read_win(self, timeout: float) -> list[str]:
        keys: list[str] = []
        if timeout > 0:
            self._win.wait(int(timeout * 1000))
        for down, vk, char, repeat in self._win.pending():
            ks = record_keys(down, vk, char, repeat, self.keep_case)
            if down:
                self.log(f"rec vk={vk:#04x} char={char!r} repeat={repeat} -> {ks!r}")
            keys.extend(ks)
        return keys

    def read_all(self) -> list[str]:
        """Every key pending now, in order (a burst of arrows is not dropped)."""
        keys: list[str] = []
        if not self.tty:
            return keys
        if self._win is not None:
            return self._read_win(0.0)
        while True:
            ch = self._getch()
            if ch is None:
                return keys
            # While an answer is typed, 0xE0 may be a typed letter (a-grave): it is not read blind.
            blind = not self.keep_case
            k = decode_key(ch, lambda: self._getch(self.ESC_WAIT), keep_case=self.keep_case,
                           ext=lambda: self._getch(self.ESC_WAIT, after_prefix=blind))
            self.log(f"key {k!r}")
            if k:
                keys.append(k)

    def read(self) -> str | None:
        """One key: a letter (lower case), or `up`, `down`, `enter`, `esc`, `backspace`."""
        ks = self.read_all()
        return ks[0] if ks else None

    def wait_keys(self, seconds: float) -> list[str]:
        """Sleep up to `seconds`, returning at once with every key pressed."""
        end = time.time() + seconds
        while True:
            if self._win is not None:
                ks = self._read_win(max(0.0, min(0.25, end - time.time())))
                if ks or time.time() >= end:
                    return ks
                continue
            ks = self.read_all()
            if ks or time.time() >= end:
                return ks
            time.sleep(0.01)

    def wait(self, seconds: float) -> str | None:
        ks = self.wait_keys(seconds)
        return ks[0] if ks else None
