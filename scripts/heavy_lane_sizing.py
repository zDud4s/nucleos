#!/usr/bin/env python3
"""Tree lane size for the heavy broker (spec 2026-12-19-faixas-de-arvore-no-broker-design,
D2/D5/D6/D10). Standard library only; never imports heavy.py.

`compute()` is called about every 5 s by several broker processes. It returns the deciding lane
weight, the shadow (dynamic) pair and the two idle thresholds, and records one row per tree
admitted/finished in `lanes_shadow.jsonl`. NUCLEOS_HEAVY_LANE_WEIGHT_MODE picks `fixed` (default),
`shadow` or `auto`; any failure means `fixed`.

The observation (shadow pair and rows) runs in every mode, because it decides nothing and its 14
days have to start with F1. In `auto` a 7-day canary reverts to `fixed` for good when the class-0
wait p90 passes 180 s or the median tree duration rises more than 10 %; delete
`lanes_canary_reverted.json` and `lanes_canary.json` to arm it again.

Percentiles: `lend_idle_s` is the p90 and `lane_idle_s` the p95 of the idle gap between
consecutive requests of the same tree (time with a request queued or held does not count).
"""

from __future__ import annotations

import datetime
import json
import math
import os
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import heavy_cost as hc  # noqa: E402

MODE_ENV = "NUCLEOS_HEAVY_LANE_WEIGHT_MODE"
MODES = ("fixed", "auto", "shadow")
FIXED_L = hc.TREE_LANE_WEIGHT

LEND_IDLE_FALLBACK_S = 120
LANE_IDLE_FALLBACK_S = 1800
LEND_PCT, LANE_PCT = 0.90, 0.95
MIN_GAP_SAMPLES = 20
LEND_BOUNDS_S = (30, 1800)
LANE_BOUNDS_S = (300, 7200)

HISTORY_TREES = 30
HISTORY_S = 14 * 86400
CACHE_MAX_AGE_S = 300.0
ACTIVE_STALE_S = 30.0
TAIL_BYTES = 32 * 1024 * 1024  # covers log.jsonl plus its rotated generations (8 MiB each)
LOCK_STALE_S = 30.0

CANARY_S = 7 * 86400
CANARY_GAP_S = 86400  # auto unseen for longer than this restarts the canary
CANARY_WAIT_P90_S = 180.0
CANARY_DURATION_RISE = 1.10
CANARY_MIN_WAITS = 20
CANARY_MIN_DURATIONS = 5

CACHE_FILE = "lanes_sizing_cache.json"
STATE_FILE = "lanes_sizing_state.json"
CANARY_FILE = "lanes_canary.json"
REVERTED_FILE = "lanes_canary_reverted.json"
SHADOW_FILE = "lanes_shadow.jsonl"
LOCK_FILE = "lanes_sizing.lock"


# ----------------------------------------------------------------------------- small helpers

def _num(v) -> bool:
    return isinstance(v, (int, float)) and not isinstance(v, bool) and math.isfinite(v)


def epoch_s(v) -> float | None:
    """Epoch seconds from seconds, milliseconds or an ISO 8601 string; None when unusable."""
    if _num(v):
        return v / 1000.0 if v > 1e11 else float(v)
    if isinstance(v, str):
        try:
            d = datetime.datetime.fromisoformat(v.replace("Z", "+00:00"))
        except ValueError:
            return None
        if d.tzinfo is None:
            d = d.replace(tzinfo=datetime.timezone.utc)
        return d.timestamp()
    return None


def percentile(values: list, q: float) -> float | None:
    """Nearest-rank percentile; None for no values."""
    if not values:
        return None
    ordered = sorted(values)
    return ordered[max(0, math.ceil(q * len(ordered)) - 1)]


def median(values: list) -> float | None:
    if not values:
        return None
    ordered = sorted(values)
    mid = len(ordered) // 2
    return ordered[mid] if len(ordered) % 2 else (ordered[mid - 1] + ordered[mid]) / 2


def _read_json(path: Path) -> dict | None:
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


def _write_json(path: Path, data: dict) -> None:
    if not _may_write(path.parent):
        return
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(f"{path.name}.{os.getpid()}.tmp")
    tmp.write_text(json.dumps(data), encoding="utf-8")
    try:
        os.replace(tmp, path)
    except OSError:
        tmp.unlink(missing_ok=True)
        raise


def read_jsonl_rows(path: Path, tail_bytes: int = TAIL_BYTES) -> list[dict]:
    """The dict rows in the last `tail_bytes` of `path`; a cut first line is dropped."""
    try:
        with open(path, "rb") as f:
            size = f.seek(0, os.SEEK_END)
            f.seek(max(0, size - tail_bytes))
            data = f.read()
    except OSError:
        return []
    rows = []
    for line in data.split(b"\n"):
        try:
            row = json.loads(line)
        except ValueError:
            continue
        if isinstance(row, dict):
            rows.append(row)
    return rows


# ----------------------------------------------------------------------------- log rows

def normalize(row: dict) -> dict | None:
    """The fields the lane maths needs, in seconds; None for a row written before `t_enq`."""
    enq = epoch_s(row.get("t_enq"))
    if enq is None:
        return None
    start = epoch_s(row.get("t_start"))
    end = epoch_s(row.get("t_end"))
    start = enq if start is None else max(enq, start)
    end = start if end is None else max(start, end)
    weight = row.get("weight")
    # Light-lane and nested jobs take no capacity of their own.
    free = row.get("lane") == "light" or row.get("nested") or row.get("in_held")
    wait = row.get("lane_wait_s")
    if not _num(wait):
        wait = row.get("wait_queue_s")
    return {
        "enq": enq, "start": start, "end": end,
        "weight": 0 if free or not _num(weight) else weight,
        "tree": row.get("tree_lane") or None, "cls": row.get("tree_class"),
        "wait": wait if _num(wait) else None,
        "lent": row.get("lent"), "overrun": row.get("lend_overrun"),
    }


def load_log(state_dir: Path, since: float) -> list[dict]:
    """Normalized rows that ended at or after `since`, from log.jsonl and, while they are still
    needed and within TAIL_BYTES, its rotated generations."""
    out: list[dict] = []
    left = TAIL_BYTES
    for name in ("log.jsonl", "log.jsonl.1", "log.jsonl.2", "log.jsonl.3"):
        if left <= 0:
            break
        path = Path(state_dir) / name
        try:
            size = path.stat().st_size
        except OSError:
            continue
        rows = [r for r in map(normalize, read_jsonl_rows(path, left)) if r]
        left -= size
        out.extend(r for r in rows if r["end"] >= since)
        if rows and min(r["end"] for r in rows) < since:
            break
    return out


def peak_weight(rows: list[dict]) -> float:
    """Largest simultaneous weight (queued or held: enqueue to end) of these requests."""
    events = []
    for r in rows:
        events.append((r["enq"], 1, r["weight"]))
        events.append((r["end"], 0, -r["weight"]))  # ends sort before starts at the same instant
    total = peak = 0
    for _, _, delta in sorted(events):
        total += delta
        peak = max(peak, total)
    return peak


def idle_gaps(rows: list[dict]) -> list[float]:
    """For each pair of consecutive requests of one tree (by enqueue), the time between them with
    no request of that tree queued or held."""
    by_tree: dict = {}
    for r in rows:
        if r["tree"]:
            by_tree.setdefault(r["tree"], []).append(r)
    gaps = []
    for reqs in by_tree.values():
        reqs.sort(key=lambda r: r["enq"])
        busy_until = reqs[0]["end"]
        for r in reqs[1:]:
            gaps.append(max(0.0, r["enq"] - busy_until))
            busy_until = max(busy_until, r["end"])
    return gaps


def _idle_value(gaps: list, q: float, fallback: int, bounds: tuple) -> int:
    if len(gaps) < MIN_GAP_SAMPLES:
        return fallback
    return int(min(bounds[1], max(bounds[0], math.ceil(percentile(gaps, q)))))


def summarize(rows: list[dict], now: float) -> dict:
    by_tree: dict = {}
    for r in rows:
        if r["tree"]:
            by_tree.setdefault(r["tree"], []).append(r)
    trees = {}
    for tree, reqs in by_tree.items():
        class0 = [r for r in reqs if r["cls"] == 0 and r["weight"] > 0]
        trees[tree] = {"d": peak_weight(class0) if class0 else None,
                       "last": max(r["end"] for r in reqs)}
    gaps = idle_gaps(rows)
    lend = _idle_value(gaps, LEND_PCT, LEND_IDLE_FALLBACK_S, LEND_BOUNDS_S)
    lane = _idle_value(gaps, LANE_PCT, LANE_IDLE_FALLBACK_S, LANE_BOUNDS_S)
    return {
        "v": 1, "ts": now, "trees": trees,
        "c0_waits": [[r["enq"], r["wait"]] for r in rows
                     if r["cls"] == 0 and r["wait"] is not None and r["enq"] >= now - CANARY_S],
        "lend_idle_s": lend, "lane_idle_s": max(lane, lend),
    }


def _summary(state_dir: Path, now: float, fresh: bool = False) -> dict:
    """The log summary, from the cache while it is younger than CACHE_MAX_AGE_S."""
    path = state_dir / CACHE_FILE
    cached = _read_json(path)
    if cached is not None and (cached.get("v") != 1 or not _num(cached.get("ts"))):
        cached = None
    if cached is not None and not fresh:
        if 0 <= now - cached["ts"] < CACHE_MAX_AGE_S:
            return cached
        try:  # claim the refresh, so the other callers keep using the old summary meanwhile
            _write_json(path, {**cached, "ts": now})
        except OSError:
            pass
    out = summarize(load_log(state_dir, now - HISTORY_S), now)
    try:
        _write_json(path, out)
    except OSError:
        pass
    return out


def dynamic_weight(summary: dict, active_ids: set, capacity: int, now: float) -> int:
    """clamp(ceil(p75(D_T) of the last 30 finished trees), 1, capacity); FIXED_L with no history."""
    done = sorted(
        (t["last"], t["d"]) for tree, t in summary["trees"].items()
        if tree not in active_ids and t["d"] is not None and t["last"] >= now - HISTORY_S)
    p75 = percentile([d for _, d in done[-HISTORY_TREES:]], 0.75)
    value = FIXED_L if p75 is None else math.ceil(p75)
    return max(1, min(value, max(1, capacity)))


# ----------------------------------------------------------------------------- shadow rows

def _active_trees(active, now: float) -> dict | None:
    """{id: started (epoch s or None)}; None when the file is unusable or stale."""
    if not isinstance(active, dict) or not isinstance(active.get("trees"), list):
        return None
    ts = epoch_s(active.get("ts"))
    if ts is not None and now - ts > ACTIVE_STALE_S:
        return None
    return {t["id"]: epoch_s(t.get("started")) for t in active["trees"]
            if isinstance(t, dict) and isinstance(t.get("id"), str)}


class _Lock:
    """A non-blocking O_EXCL lock file; a holder that died is broken after LOCK_STALE_S."""

    def __init__(self, path: Path):
        self.path = path
        self.held = False

    def __enter__(self):
        for _ in (0, 1):
            try:
                os.close(os.open(str(self.path), os.O_WRONLY | os.O_CREAT | os.O_EXCL))
                self.held = True
                break
            except FileExistsError:
                try:
                    if time.time() - self.path.stat().st_mtime <= LOCK_STALE_S:
                        break
                    self.path.unlink()
                except OSError:
                    break
            except OSError:
                break
        return self.held

    def __exit__(self, *exc):
        if self.held:
            try:
                self.path.unlink()
            except OSError:
                pass
        return False


def _record(state_dir: Path, trees: dict, decision: dict, summary: dict, now: float) -> None:
    """Append `admitted`/`finished` rows for the changes in the active set. One writer at a time,
    and the state is saved before the rows, so no event is written twice. A tree that leaves the
    set and returns (parked, then resumed) is admitted once; its last `finished` row wins."""
    state_path = state_dir / STATE_FILE
    old = _read_json(state_path) or {}
    if set(trees) == set(old.get("active") or {}):
        return
    if not _may_write(state_dir):
        return
    state_dir.mkdir(parents=True, exist_ok=True)
    with _Lock(state_dir / LOCK_FILE) as held:
        if not held:
            return
        state = _read_json(state_path) or {}
        active = state.get("active") or {}
        seen = state.get("seen") or {}
        rows = []
        for tree, started in trees.items():
            if tree in active:
                continue
            if tree not in seen:
                seen[tree] = {**decision, "started": started if started is not None else now}
                rows.append({"ts": now, "event": "admitted", "tree": tree, **seen[tree]})
            active[tree] = now
        gone = [t for t in active if t not in trees]
        if gone:
            summary = _summary(state_dir, now, fresh=True)  # the last jobs must be counted
        for tree in gone:
            del active[tree]
            info = seen.get(tree) or {**decision, "started": now}
            seen[tree] = info
            rows.append({
                "ts": now, "event": "finished", "tree": tree, **info,
                "capacity": decision["capacity"], "vip_weight": decision["vip_weight"],
                "D_observed": (summary["trees"].get(tree) or {}).get("d"),
                "duration_s": round(max(0.0, now - info["started"]), 1),
            })
        for tree in [t for t, i in seen.items()
                     if t not in active and i.get("started", now) < now - 2 * HISTORY_S]:
            del seen[tree]
        _write_json(state_path, {"v": 1, "active": active, "seen": seen})
        for row in rows:
            hc.append_jsonl(state_dir / SHADOW_FILE, row)


def shadow_trees(rows: list[dict]) -> dict:
    """{tree: its last `finished` row}."""
    return {r["tree"]: r for r in rows if r.get("event") == "finished" and r.get("tree")}


# ----------------------------------------------------------------------------- canary

def _canary_allows(state_dir: Path, summary: dict, now: float) -> bool:
    """Whether `auto` may decide. Raises when the canary state cannot be trusted or saved."""
    # The revert has its own file, so a concurrent heartbeat can never undo it.
    reverted = state_dir / REVERTED_FILE
    if reverted.exists():
        return False
    path = state_dir / CANARY_FILE
    state = None
    if path.exists():
        state = _read_json(path)
        if state is None:
            raise ValueError("unreadable canary state")
    if state is None or now - state["last_seen"] > CANARY_GAP_S:
        _write_json(path, {"started": now, "last_seen": now})
        return True
    start = state["started"]
    if now - start > CANARY_S:
        if now - state["last_seen"] > 3600:
            _heartbeat(path, state, now)
        return True
    reason = None
    waits = [w for t, w in summary["c0_waits"] if t >= start]
    if len(waits) >= CANARY_MIN_WAITS and percentile(waits, 0.90) > CANARY_WAIT_P90_S:
        reason = "class-0 wait p90 above 180 s"
    done = shadow_trees(read_jsonl_rows(state_dir / SHADOW_FILE)).values()
    before = [r["duration_s"] for r in done if start - HISTORY_S <= r["ts"] < start]
    after = [r["duration_s"] for r in done if r["ts"] >= start]
    if (reason is None and len(before) >= CANARY_MIN_DURATIONS
            and len(after) >= CANARY_MIN_DURATIONS
            and median(after) > median(before) * CANARY_DURATION_RISE):
        reason = "median tree duration up more than 10 %"
    if reason:
        _write_json(reverted, {"reason": reason, "reverted_at": now, "started": start})
        return False
    if now - state["last_seen"] > 60:
        _heartbeat(path, state, now)
    return True


def _heartbeat(path: Path, state: dict, now: float) -> None:
    try:
        _write_json(path, {**state, "last_seen": now})
    except OSError:
        pass  # another process has the file open; the next call writes it


# ----------------------------------------------------------------------------- compute

def _result(mode, weight, shadow_weight, capacity, vip_weight, lend, lane) -> dict:
    n = hc.lane_count(capacity, shadow_weight, vip_weight, "shadow")[0]
    return {"mode": mode, "lane_weight": weight,
            "shadow": {"lane_weight": shadow_weight, "lane_count": n},
            "lend_idle_s": lend, "lane_idle_s": lane}


def compute(state_dir: Path, *, capacity: int, vip_weight: int, active: dict | None,
            now: float) -> dict:
    """Never raises; on any failure the answer is the fixed lane size."""
    try:
        state_dir = Path(state_dir)
        mode = os.environ.get(MODE_ENV, "").strip().lower()
        mode = mode if mode in MODES else "fixed"
        summary = _summary(state_dir, now)
        trees = _active_trees(active, now)
        dyn = dynamic_weight(summary, set(trees or ()), capacity, now)
        if trees is not None:
            try:
                decision = {
                    "fixed_n": hc.lane_count(capacity, FIXED_L, vip_weight, "fixed")[0],
                    "dyn_n": hc.lane_count(capacity, dyn, vip_weight, "shadow")[0],
                    "D_predicted": dyn, "capacity": capacity, "vip_weight": vip_weight,
                }
                _record(state_dir, trees, decision, summary, now)
            except Exception:
                pass  # observation only: it must not change the decision
        weight = FIXED_L
        if mode == "auto":
            if _canary_allows(state_dir, summary, now):
                weight = dyn
            else:
                mode = "fixed"
        return _result(mode, weight, dyn, capacity, vip_weight,
                       summary["lend_idle_s"], summary["lane_idle_s"])
    except Exception:
        return _result("fixed", FIXED_L, FIXED_L, capacity, vip_weight,
                       LEND_IDLE_FALLBACK_S, LANE_IDLE_FALLBACK_S)
