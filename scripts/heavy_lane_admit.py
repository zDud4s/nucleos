"""Admission by tree lanes (spec 2026-12-19-faixas-de-arvore-no-broker-design, D4, D6, D8-D10).

`load` answers None whenever lanes_active.json is missing, unreadable or older than
heavy_lane_state.STALE_S, or on any failure: heavy.py then behaves exactly as it did before lanes.

Classes: 0 = a tree with a lane whose held weight plus the request fits its lane(s), or that holds
nothing and asks for no more than an ordinary job's weight; 1 = a tree with a lane above that;
2 = no lane (a request without a tree included). Class 0 needs only held_total + w <= capacity;
classes 1 and 2 also have to leave every other tree's unused reservation free, unless they may
borrow it: class 2 borrows from any owner that holds nothing and has nothing queued; class 1 only a
short job, from such an owner idle for lend_idle_s. A lent reservation comes back without
preemption: the owner's request takes the next freed slot. A request the reservations refuse goes
behind the ones they admit. VIP is never limited, and nothing here ever kills, freezes or evicts.
"""

from __future__ import annotations

import json
import math
import os
import time
from pathlib import Path

import heavy_cost
import heavy_lane_state as state_mod

LEND_MAX_S = 180
MIN_SAMPLES = 20
LOG_TAIL_BYTES = 2 * 1024 * 1024
VIOLATIONS_FILE = "lend_violations.json"

_durations: dict[str, tuple[tuple, dict]] = {}


def _num(v) -> bool:
    return isinstance(v, (int, float)) and not isinstance(v, bool)


def _weight(rec: dict) -> int:
    w = rec.get("weight")
    return w if isinstance(w, int) and not isinstance(w, bool) and w > 0 else 1


def _is_vip(rec: dict) -> bool:
    prio = rec.get("prio")
    return _num(prio) and prio < 0


def lendable_classes(state_dir: Path) -> dict[str, float]:
    """{argv class: p75 seconds} of the classes with at least MIN_SAMPLES timed runs in the tail
    of log.jsonl whose p75 is at most LEND_MAX_S."""
    path = Path(state_dir) / "log.jsonl"
    try:
        stat = path.stat()
        stamp = (stat.st_mtime_ns, stat.st_size)
        cached = _durations.get(str(path))
        if cached and cached[0] == stamp:
            return cached[1]
        with open(path, "rb") as fh:
            fh.seek(max(0, stat.st_size - LOG_TAIL_BYTES))
            lines = fh.read().splitlines()
    except OSError:
        return {}
    samples: dict[str, list[float]] = {}
    for line in lines:
        try:
            row = json.loads(line)
            cls, start, end = row.get("cls"), row.get("t_start"), row.get("t_end")
        except (ValueError, AttributeError):  # the cut first line, or not an object
            continue
        if isinstance(cls, str) and _num(start) and _num(end) and end >= start:
            samples.setdefault(cls, []).append((end - start) / 1000)
    out = {}
    for cls, values in samples.items():
        if len(values) >= MIN_SAMPLES:
            p75 = sorted(values)[math.ceil(0.75 * len(values)) - 1]
            if p75 <= LEND_MAX_S:
                out[cls] = p75
    _durations[str(path)] = (stamp, out)
    return out


def _settings(state_dir: Path) -> tuple[float, float]:
    """(lend_idle_s, lane_idle_s) as published in lane_trees.json."""
    data = state_mod._load(state_dir / "lane_trees.json") or {}
    lend, lane = data.get("lend_idle_s"), data.get("lane_idle_s")
    return (lend if _num(lend) and lend >= 0 else state_mod.LEND_IDLE_S,
            lane if _num(lane) and lane > 0 else state_mod.LANE_IDLE_S)


def _idle_s(state_dir: Path, tree: dict, now: float) -> float:
    """Seconds since the tree's last request, as far as anybody recorded one; 0 when nobody did
    (an unknown idleness never costs a tree its lane or lends it)."""
    trees = (state_mod._load(state_dir / "lane_trees.json") or {}).get("trees")
    mine = trees.get(tree.get("id")) if isinstance(trees, dict) else None
    seen = [t for t in ((mine or {}).get("last_request"), tree.get("last_request")) if _num(t)]
    if not seen and _num(tree.get("started")):
        seen = [tree["started"]]
    return max(0.0, now - max(seen)) if seen else 0.0


class Lanes:
    """One look at the lanes: the trees that own one and what is held and queued right now."""

    def __init__(self, state_dir: Path, active: dict, held: list[dict], queued: list[dict],
                 capacity: int, now: float):
        self.state_dir = state_dir
        self.capacity = capacity
        self.held = [dict(r) for r in held]
        lanes = state_mod._load(state_dir / "lanes.json") or {}
        weight = lanes.get("lane_weight", heavy_cost.TREE_LANE_WEIGHT)
        self.lane_count, self.lane_weight = heavy_cost.lane_count(
            capacity, weight, state_mod.vip_weight(self.held), "fixed")
        lend_idle_s, lane_idle_s = _settings(state_dir)
        waiting = active.get("waiting")
        self.waiting = waiting if _num(waiting) else 0

        queued_trees = {r.get("tree") for r in queued if r.get("tree") and not r.get("lane_lost")}
        busy = queued_trees | {r.get("tree") for r in self.held if r.get("tree")}
        self.owners: set[str] = set()
        self.vacant: set[str] = set()  # owners holding and queueing nothing: lent to class 2
        self.lendable: set[str] = set()  # the vacant ones idle long enough for class 1 too
        for tree in active["trees"]:
            tid = tree.get("id") if isinstance(tree, dict) else None
            if not tid:
                continue
            if tid not in busy:
                idle = _idle_s(state_dir, tree, now)
                asking = any(r.get("tree") == tid for r in queued)  # only lane_lost ones
                if idle >= lane_idle_s or asking:
                    continue
                self.vacant.add(tid)
                if idle >= lend_idle_s:
                    self.lendable.add(tid)
            self.owners.add(tid)

    # ------------------------------------------------------------------ accounting

    def _held_total(self) -> int:
        return sum(_weight(r) for r in self.held)

    def _held_of(self, tree: str) -> int:
        return sum(_weight(r) for r in self.held if r.get("tree") == tree)

    def _extra_lanes(self) -> int:
        """Unowned lanes an active tree may spread into: none as soon as a tree waits for one."""
        return 0 if self.waiting else max(0, self.lane_count - len(self.owners))

    def _reserved(self, own: str | None) -> dict[str, int]:
        """{tree: unused reservation} of every owner but `own`, whose lane is there for it."""
        out = {t: max(0, self.lane_weight - self._held_of(t)) for t in self.owners if t != own}
        return {t: w for t, w in out.items() if w}

    def _suites(self, tree: str) -> int:
        return heavy_cost.held_suites([r for r in self.held if r.get("tree") == tree])

    def classify(self, rec: dict) -> int:
        tree = rec.get("tree")
        if not tree or tree not in self.owners or rec.get("lane_lost"):
            return 2
        extra = self._extra_lanes()
        over = sum(max(0, self._held_of(t) - self.lane_weight) for t in self.owners if t != tree)
        budget = self.lane_weight + max(0, extra * self.lane_weight - over)
        # An idle lane always runs one ordinary job, however narrow the lane: otherwise trees
        # with one-unit lanes reserve against each other and no two-unit job is ever admitted.
        if not self._held_of(tree):
            budget = max(budget, heavy_cost.LANE_WEIGHT_DEFAULT)
        if self._held_of(tree) + _weight(rec) > budget:
            return 1
        # One full suite per lane.
        if heavy_cost.is_suite_class(rec.get("cls")) and self._suites(tree) >= 1 + extra:
            return 1
        return 0

    def check(self, rec: dict) -> dict:
        """What admitting `rec` now would mean: {"ok", "tree_class", "lent", "lent_from", "why",
        "reserved"}, the last True when the reservations alone refuse it (capacity would not).
        Changes nothing."""
        cls = self.classify(rec)
        out = {"ok": True, "tree_class": cls, "lent": False, "lent_from": [], "why": "",
               "reserved": False}
        if _is_vip(rec):
            return out
        total, weight = self._held_total(), _weight(rec)
        if total and total + weight > self.capacity:
            out.update(ok=False, why=f"lane: {total}+{weight} over capacity {self.capacity}")
            return out
        if cls == 0:
            return out
        reserved = self._reserved(rec.get("tree"))
        need = total + weight + sum(reserved.values()) - self.capacity
        if need <= 0 or not reserved:
            return out
        source = self.vacant if cls == 2 else self.lendable
        from_trees = sorted(t for t in reserved if t in source)
        if (need <= sum(reserved[t] for t in from_trees)
                and (cls == 2 or rec.get("cls") in lendable_classes(self.state_dir))):
            out.update(lent=True, lent_from=from_trees)
            return out
        out.update(ok=False, reserved=True, why=f"lane: {sum(reserved.values())} reserved for "
                                                f"{len(reserved)} tree(s), class {cls}")
        return out

    def order_key(self, rec: dict) -> tuple[int, int, int]:
        """(passed over, class, rank) of a request that is not VIP, sorted ascending.

        Passed over: a class 1/2 request that the reservations refuse goes behind the ones that
        can run, so it never blocks the head of the queue for them. A capacity refusal keeps its
        place. Rank 0: a tree that lost its lane for idling (head of class 2), and an owner
        whose lane is lent out (next freed capacity is its own)."""
        got = self.check(rec)
        cls = got["tree_class"]
        passed = 1 if got["reserved"] else 0
        rank = 1
        if cls == 2 and rec.get("lane_lost"):
            rank = 0
        elif cls == 0 and any(r.get("lent") and rec.get("tree") in (r.get("lent_from") or ())
                              for r in self.held):
            rank = 0
        return (passed, cls, rank)

    def suites_held(self, rec: dict, suites_held: int) -> int:
        """The suite count the global cap sees: a class 0 suite is capped by its own lanes."""
        return 0 if self.classify(rec) == 0 else suites_held

    def admit(self, rec: dict) -> tuple[bool, str]:
        """Gate `rec` and write tree_class / lent / lent_from on it."""
        got = self.check(rec)
        rec["tree_class"] = got["tree_class"]
        rec["lent"] = got["lent"]
        rec["lent_from"] = got["lent_from"]
        return got["ok"], got["why"]

    def add_held(self, rec: dict) -> None:
        self.held.append(dict(rec))
        if rec.get("tree"):
            self.vacant.discard(rec["tree"])
            self.lendable.discard(rec["tree"])


def load(state_dir: Path, held: list[dict], queued: list[dict], capacity: int,
         now: float | None = None) -> Lanes | None:
    """The current lanes, or None (no lanes: behave as before). `held` are the regular held
    records (no fast-lane ones). Never raises."""
    try:
        state_dir = Path(state_dir)
        now = time.time() if now is None else now
        active = state_mod.read_active(state_dir, now)
        if active is None:
            return None
        return Lanes(state_dir, active, held, queued, capacity, now)
    except Exception:
        return None


def mark_request(state_dir: Path, rec: dict, others: list[dict], now: float | None = None) -> None:
    """Call before the request is recorded anywhere: stamps t_enq, and `lane_lost` on the first
    request of a tree that idled past lane_idle_s (it gave its lane up and asks again).
    `others` are the live queue/ and held/ records. Never raises."""
    try:
        state_dir = Path(state_dir)
        now = time.time() if now is None else now
        rec["t_enq"] = now
        active = state_mod.read_active(state_dir, now)
        tid = rec.get("tree")
        if active is None or not tid or any(r.get("tree") == tid for r in others):
            return
        for tree in active["trees"]:
            if isinstance(tree, dict) and tree.get("id") == tid:
                if _idle_s(state_dir, tree, now) >= _settings(state_dir)[1]:
                    rec["lane_lost"] = True
    except Exception:
        pass


def violations(state_dir: Path) -> int:
    n = (state_mod._load(Path(state_dir) / VIOLATIONS_FILE) or {}).get("count")
    return n if isinstance(n, int) else 0


def finish(state_dir: Path, rec: dict, t_start: int | None, t_end: int, queued: list[dict],
           now: float | None = None) -> None:
    """A job ended (times in epoch ms). A lent one records whether it overran LEND_MAX_S, and
    counts a violation when an owner it borrowed from has been waiting behind it for more than
    LEND_MAX_S + settle. `queued` are the live queue/ records. Never raises."""
    try:
        if not rec.get("lent") or not _num(t_start):
            return
        rec["lend_overrun"] = (t_end - t_start) / 1000 > LEND_MAX_S
        now = t_end / 1000 if now is None else now
        limit = LEND_MAX_S + heavy_cost.settle_s()
        lent_from = set(rec.get("lent_from") or ())
        if any(r.get("tree") in lent_from and _num(r.get("t_enq"))
               and now - max(r["t_enq"], t_start / 1000) > limit for r in queued):
            import heavy_broker_mark

            if not heavy_broker_mark.may_write(state_dir):
                return
            path = Path(state_dir) / VIOLATIONS_FILE
            tmp = path.with_name(f"{path.name}.{os.getpid()}.tmp")
            tmp.write_text(json.dumps({"count": violations(state_dir) + 1}), encoding="utf-8")
            os.replace(tmp, path)
    except Exception:
        pass


def status_line(state_dir: Path) -> str:
    return f"lend violations: {violations(state_dir)}"
