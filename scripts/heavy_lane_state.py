"""Lane state the broker shares with the daemon (spec "faixas de arvore no broker", D2/D3/D5/D7).

Files in the state dir, all `ts` epoch seconds, written atomically (tmp + replace):
  lanes.json         broker writes: lane size and count
  lanes_active.json  daemon writes: active trees and how many wait for a lane
  lane_trees.json    broker writes: last request and busy flag of each tree

Everything here is fail-open: nothing raises into a run, and a missing or stale
lanes_active.json means "behave as if there were no lanes". This module changes no admission.
"""

from __future__ import annotations

import json
import os
import time
from pathlib import Path

HEARTBEAT_S = 5.0  # files older than this are rewritten
STALE_S = 30.0  # lanes_active.json older than this is ignored
CHECK_EVERY_S = 1.0  # one process looks at the file age at most this often
LEND_IDLE_S = 120
LANE_IDLE_S = 1800
RECORD_DIRS = ("queue", "held", "light")

_checked: dict[str, float] = {}


def _num(v) -> bool:
    return isinstance(v, (int, float)) and not isinstance(v, bool)


def _load(path: Path) -> dict | None:
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    return data if isinstance(data, dict) else None


def _may_write(directory) -> bool:
    """False when a newer broker version owns `directory` (heavy_broker_mark); fail-open."""
    try:
        import heavy_broker_mark

        return heavy_broker_mark.may_write(directory)
    except Exception:
        return True


def _write(path: Path, data: dict) -> None:
    if not _may_write(path.parent):
        return
    tmp = path.with_name(f"{path.name}.{os.getpid()}.tmp")
    try:
        tmp.write_text(json.dumps(data), encoding="utf-8")
        os.replace(tmp, path)
    except OSError:  # a reader holding the file open (Windows): the next beat writes it
        try:
            os.unlink(tmp)
        except OSError:
            pass


def read_active(state_dir: Path, now: float | None = None) -> dict | None:
    """lanes_active.json, or None when missing, unreadable, malformed or older than STALE_S."""
    data = _load(Path(state_dir) / "lanes_active.json")
    now = time.time() if now is None else now
    if data is None or not _num(data.get("ts")) or not isinstance(data.get("trees"), list):
        return None
    return data if now - data["ts"] <= STALE_S else None


def vip_weight(held: list[dict], vip_prio: int = -1) -> int:
    """Summed weight of the held VIP / postgate records."""
    total = 0
    for rec in held:
        if rec.get("prio") == vip_prio:
            w = rec.get("weight")
            total += w if isinstance(w, int) and w > 0 else 1
    return total


def sizing(state_dir: Path, *, capacity: int, vip: int, active: dict | None, now: float) -> dict:
    """The lanes.json and lane_trees.json settings: heavy_lane_sizing.compute, or the fixed
    defaults on any failure (the module absent included)."""
    import heavy_cost  # a sibling script; the caller's try covers a missing one

    def count(weight, mode):
        n, l_ef = heavy_cost.lane_count(capacity, weight, vip, mode)
        return n, l_ef

    try:
        import heavy_lane_sizing  # type: ignore

        got = heavy_lane_sizing.compute(Path(state_dir), capacity=capacity, vip_weight=vip,
                                        active=active, now=now)
        n, l_ef = count(got["lane_weight"], got["mode"])
        return {
            "mode": got["mode"], "lane_weight": l_ef, "lane_count": n,
            "shadow": {"lane_weight": got["shadow"]["lane_weight"],
                       "lane_count": got["shadow"]["lane_count"]},
            "lend_idle_s": got["lend_idle_s"], "lane_idle_s": got["lane_idle_s"],
        }
    except Exception:
        n, l_ef = count(heavy_cost.TREE_LANE_WEIGHT, "fixed")
        return {
            "mode": "fixed", "lane_weight": l_ef, "lane_count": n,
            "shadow": {"lane_weight": l_ef, "lane_count": n},
            "lend_idle_s": LEND_IDLE_S, "lane_idle_s": LANE_IDLE_S,
        }


def _trees(previous: dict | None, records: list[dict], touch, done_pid, lane_idle_s,
           now: float) -> dict:
    """Trees of lane_trees.json: busy ones have a queued or held record; an idle one keeps its
    last request until it is older than lane_idle_s."""
    busy = {r["tree"] for r in records if r.get("tree") and r.get("pid") != done_pid}
    last: dict[str, float] = {}
    old = (previous or {}).get("trees")
    for tid, entry in (old.items() if isinstance(old, dict) else ()):
        ts = entry.get("last_request") if isinstance(entry, dict) else None
        if _num(ts) and now - ts <= lane_idle_s:
            last[tid] = ts
    for tid in busy | ({touch} if touch else set()):
        last[tid] = now
    return {tid: {"last_request": ts, "busy": tid in busy} for tid, ts in sorted(last.items())}


def beat(state_dir: Path, *, capacity, records, own: dict | None = None, touch: str | None = None,
         done_pid: int | None = None, force: bool = False, now: float | None = None) -> bool:
    """Rewrite lanes.json and lane_trees.json when they are older than HEARTBEAT_S, or now with
    `force` or `touch` (a tree that made or ended a request). `capacity` is a callable,
    `records(subdir)` returns the live records of queue/, held/ or light/, `own` is the caller's
    record while it waits (a lock waiter is in none of those). `done_pid`'s records are over.
    True when written. Never raises."""
    try:
        state_dir = Path(state_dir)
        force = force or bool(touch)
        now = time.time() if now is None else now
        key = str(state_dir)
        if not force:
            if 0 <= now - _checked.get(key, float("-inf")) < CHECK_EVERY_S:
                return False
            _checked[key] = now
            ts = (_load(state_dir / "lanes.json") or {}).get("ts")
            if _num(ts) and 0 <= now - ts < HEARTBEAT_S:
                return False
        found = {sub: list(records(sub)) for sub in RECORD_DIRS}
        live = [r for sub in RECORD_DIRS for r in found[sub]]
        if own:
            live.append(own)
        cap = capacity()
        vip = vip_weight(found["held"])
        size = sizing(state_dir, capacity=cap, vip=vip, active=read_active(state_dir, now),
                      now=now)
        state_dir.mkdir(parents=True, exist_ok=True)
        trees = _trees(_load(state_dir / "lane_trees.json"), live, touch, done_pid,
                       size["lane_idle_s"], now)
        _write(state_dir / "lane_trees.json", {
            "v": 1, "ts": now, "lend_idle_s": size["lend_idle_s"],
            "lane_idle_s": size["lane_idle_s"], "trees": trees})
        # lanes.json goes last: its age says how old both are.
        _write(state_dir / "lanes.json", {
            "v": 1, "ts": now, "mode": size["mode"], "lane_weight": size["lane_weight"],
            "lane_count": size["lane_count"], "capacity": cap, "vip_weight": vip,
            "shadow": size["shadow"]})
        return True
    except Exception:
        return False


def record_fields(rec: dict, row: dict, t_enq: int | None, t_start: int | None,
                  t_end: int) -> None:
    """Add the D5 log fields to `row` (times in epoch ms), from the request record's keys
    `tree`, `tree_class`, `lent` and `lend_overrun`. Never overwrites a field already set."""
    tree_class = rec.get("tree_class")
    if tree_class not in (0, 1, 2):
        tree_class = 2
    for key, value in (
        ("t_enq", t_enq), ("t_start", t_start), ("t_end", t_end),
        ("tree_lane", rec.get("tree") or None), ("tree_class", tree_class),
        ("lent", bool(rec.get("lent", False))),
        ("lane_wait_s", row.get("wait_queue_s") if tree_class == 0 else None),
        ("lend_overrun", bool(rec.get("lend_overrun", False))),
    ):
        row.setdefault(key, value)


def status_lines(state_dir: Path, now: float | None = None) -> list[str]:
    """The lane part of `heavy.py status`: size, owners with their idleness, tree queue."""
    state_dir = Path(state_dir)
    now = time.time() if now is None else now
    lanes = _load(state_dir / "lanes.json")
    trees = (_load(state_dir / "lane_trees.json") or {}).get("trees")
    trees = trees if isinstance(trees, dict) else {}
    if lanes is None:
        head = "lanes: no lanes.json"
    else:
        age = f"{max(0, int(now - lanes['ts']))}s ago" if _num(lanes.get("ts")) else "?"
        head = (f"lanes: {lanes.get('lane_count')} x weight {lanes.get('lane_weight')}  "
                f"mode {lanes.get('mode')}  capacity {lanes.get('capacity')}  "
                f"vip {lanes.get('vip_weight')}  (written {age})")
    active = read_active(state_dir, now)
    if active is None:
        out = [head + "  inactive: lanes_active.json missing or stale"]
        owners = {tid: None for tid in trees}
        queue = "tree queue: unknown"
    else:
        out = [head]
        owners = {t["id"]: t.get("last_request") for t in active["trees"]
                  if isinstance(t, dict) and t.get("id")}
        queue = f"tree queue: {active.get('waiting', 0)} waiting"
    for tid, daemon_last in owners.items():
        mine = trees.get(tid) if isinstance(trees.get(tid), dict) else {}
        seen = [t for t in (daemon_last, mine.get("last_request")) if _num(t)]
        if mine.get("busy"):
            state = "busy"
        elif seen:
            state = f"idle {max(0, int(now - max(seen)))}s"
        else:
            state = "idle ?"
        out.append(f"  tree {tid}: {state}")
    out.append(queue)
    return out
