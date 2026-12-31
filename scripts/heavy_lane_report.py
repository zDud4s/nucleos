#!/usr/bin/env python3
"""Tree lanes: the 7-day F1 acceptance and the shadow -> auto eligibility (spec
2026-12-19-faixas-de-arvore-no-broker-design, D5/D7/D9).

    python scripts/heavy_lane_report.py [--dir STATE_DIR] [--trees-file FILE] [--capacity N]
                                        [--activated WHEN] [--json]

Request data comes from the broker's log.jsonl and lanes_shadow.jsonl; tree data only from the
daemon API (`GET /trees/overview`, `GET /trees/{id}`) or from `--trees-file` (a list of trees, or
`{"trees": [...]}`, with the same fields). A check whose data is missing is `unknown`, never `pass`.

`/trees/overview` keeps finished trees for 7 days only, so the 14-day duration baseline needs a
`--trees-file` saved before and after activation. Lend violations are computed from log rows (a
`lend_overrun` job during which an owner request waited more than 188 s): the admission code's own
counter is not visible here. Capacity is the current one (lanes.json), not its history.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import heavy_lane_sizing as sizing  # noqa: E402

DAY_S = 86400
WINDOW_S = 7 * DAY_S
BASELINE_S = 14 * DAY_S
SATURATION_MIN = 0.30
WAIT_P50_S, WAIT_P90_S = 30.0, 180.0
DIVERGENT_WAIT_S = 600.0
LEND_LIMIT_S = 180.0 + 8.0  # LEND_MAX_S + settle
UTILIZATION_MIN = 0.85
MIN_DURATIONS = 5
SHADOW_MIN_DAYS, SHADOW_MIN_TREES = 14, 30
SHADOW_MAX_ERROR, SHADOW_MIN_SERVABLE = 0.25, 0.80
DEFAULT_CAPACITY = 4
TREE_TIMEOUT_S = 60.0
OVERVIEW_TIMEOUT_S = 300.0


def state_dir() -> Path:
    override = os.environ.get("NUCLEOS_HEAVY_DIR")
    return Path(override) if override else Path.home() / ".nucleos" / "heavy"


def check(name: str, ok: bool | None, detail: str) -> dict:
    return {"name": name, "status": "unknown" if ok is None else "pass" if ok else "fail",
            "detail": detail}


def overall(checks: list[dict]) -> str:
    statuses = {c["status"] for c in checks}
    return "fail" if "fail" in statuses else "unknown" if "unknown" in statuses else "pass"


# ----------------------------------------------------------------------------- tree data

def fetch_trees(client=None) -> list[dict] | None:
    """The overview's trees, each completed with `GET /trees/{id}`; None when unreachable."""
    if client is None:
        import tree_view  # the daemon authentication every script uses
        client = tree_view.Client()
    try:
        listed = client.get("/trees/overview", OVERVIEW_TIMEOUT_S)["trees"]
    except (OSError, ValueError, KeyError, TypeError):
        return None
    out = []
    for tree in listed:
        try:
            full = client.get(f"/trees/{tree['id']}", TREE_TIMEOUT_S)
            out.append({**tree, **full})
        except (OSError, ValueError, KeyError, TypeError):
            out.append(tree)
    return out


def file_trees(path: Path) -> list[dict] | None:
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    if isinstance(data, dict):
        data = data.get("trees")
    return [t for t in data if isinstance(t, dict)] if isinstance(data, list) else None


def _duration(tree: dict) -> tuple[float, float] | None:
    """(ended, duration) of a finished tree."""
    start, end = sizing.epoch_s(tree.get("created_at")), sizing.epoch_s(tree.get("ended_at"))
    return None if start is None or end is None or end < start else (end, end - start)


# ----------------------------------------------------------------------------- time sweep

def segments(rows: list[dict], start: float, end: float):
    """(seconds, held weight, queued requests) for each stretch of [start, end]."""
    events = [(start, 0, 0), (end, 0, 0)]
    for r in rows:
        if r["weight"] <= 0:
            continue
        for lo, hi, held, queued in ((r["enq"], r["start"], 0, 1),
                                     (r["start"], r["end"], r["weight"], 0)):
            lo, hi = max(lo, start), min(hi, end)
            if hi > lo:
                events.append((lo, held, queued))
                events.append((hi, -held, -queued))
    events.sort()
    held = queued = 0
    for (at, d_held, d_queued), following in zip(events, events[1:]):
        held += d_held
        queued += d_queued
        if following[0] > at:
            yield following[0] - at, held, queued


def lend_violations(rows: list[dict]) -> int:
    """Overrun lent jobs during which another tree's owner request waited past the limit."""
    owners = [r for r in rows if r["cls"] == 0]
    count = 0
    for lent in rows:
        if not (lent["lent"] and lent["overrun"]):
            continue
        if any(o["tree"] != lent["tree"]
               and min(o["start"], lent["end"]) - max(o["enq"], lent["start"]) > LEND_LIMIT_S
               for o in owners):
            count += 1
    return count


# ----------------------------------------------------------------------------- acceptance

def acceptance(rows: list[dict], trees: list[dict] | None, capacity: int,
               activated: float | None, now: float) -> list[dict]:
    since = now - WINDOW_S if activated is None else max(activated, now - WINDOW_S)
    window = [r for r in rows if r["end"] >= since]
    total = saturated = queued_s = used = 0.0
    for seconds, held, queued in segments(window, since, now):
        total += seconds
        if queued > 0:
            queued_s += seconds
            used += seconds * min(held, capacity) / capacity
            if held >= capacity:
                saturated += seconds
    checks = []
    share = saturated / total if total and window else None
    checks.append(check("saturation >= 30 %", None if share is None else share >= SATURATION_MIN,
                        "no rows" if share is None else f"{share:.0%} of the window"))

    waits = [r["wait"] for r in window if r["cls"] == 0 and r["wait"] is not None]
    p50, p90 = sizing.percentile(waits, 0.50), sizing.percentile(waits, 0.90)
    checks.append(check(
        "class-0 wait p50 <= 30 s, p90 <= 180 s",
        None if not waits else p50 <= WAIT_P50_S and p90 <= WAIT_P90_S,
        "no class-0 rows" if not waits else f"p50 {p50:.0f} s, p90 {p90:.0f} s, n={len(waits)}"))

    checks.append(_divergence(trees, since))

    if not any(r["lent"] is not None for r in window):
        checks.append(check("lend violations = 0", None, "no rows with `lent`"))
    else:
        bad = lend_violations(window)
        checks.append(check("lend violations = 0", bad == 0, f"{bad} (from log rows)"))

    util = used / queued_s if queued_s else None
    checks.append(check("utilization >= 85 % while queued",
                        None if util is None else util >= UTILIZATION_MIN,
                        "the queue was never non-empty" if util is None else f"{util:.0%}"))

    checks.append(_durations(trees, activated, since, now))
    return checks


def _divergence(trees: list[dict] | None, since: float) -> dict:
    name = "no tree waited > 10 min by lane count divergence"
    if trees is None:
        return check(name, None, "no tree data")
    recent = [t for t in trees
              if (sizing.epoch_s(t.get("ended_at")) or float("inf")) >= since]
    fields = ("lane_count_used", "lane_count_broker", "lane_wait_s")
    known = [t for t in recent if all(t.get(f) is not None for f in fields)]
    bad = [str(t.get("id")) for t in known
           if t["lane_wait_s"] > DIVERGENT_WAIT_S
           and t["lane_count_used"] != t["lane_count_broker"]]
    if bad:
        return check(name, False, "trees: " + ", ".join(bad))
    if not known or len(known) < len(recent):
        return check(name, None, f"lane fields on {len(known)} of {len(recent)} trees")
    return check(name, True, f"{len(known)} trees")


def _durations(trees, activated, since, now) -> dict:
    name = "median tree duration not worse than the 14 days before"
    if trees is None or activated is None:
        return check(name, None, "no tree data" if trees is None else "activation time unknown")
    done = [d for d in map(_duration, trees) if d]
    before = [s for end, s in done if activated - BASELINE_S <= end < activated]
    after = [s for end, s in done if since <= end <= now]
    if len(before) < MIN_DURATIONS or len(after) < MIN_DURATIONS:
        return check(name, None, f"{len(before)} baseline and {len(after)} current trees "
                                 f"(need {MIN_DURATIONS} each)")
    old, new = sizing.median(before), sizing.median(after)
    return check(name, new <= old, f"{new:.0f} s against {old:.0f} s")


# ----------------------------------------------------------------------------- eligibility

def eligibility(shadow_rows: list[dict], rows: list[dict], now: float) -> list[dict]:
    stamps = [r["ts"] for r in shadow_rows if isinstance(r.get("ts"), (int, float))]
    days = (now - min(stamps)) / DAY_S if stamps else 0.0
    done = sizing.shadow_trees(shadow_rows)
    checks = [
        check(">= 14 days in shadow", days >= SHADOW_MIN_DAYS, f"{days:.1f} days"),
        check(">= 30 finished trees", len(done) >= SHADOW_MIN_TREES, f"{len(done)} trees"),
    ]
    errors = [abs(r["D_predicted"] - r["D_observed"]) / r["D_observed"] for r in done.values()
              if r.get("D_observed") and r.get("D_predicted") is not None]
    mean = sum(errors) / len(errors) if errors else None
    checks.append(check("mean D_T prediction error <= 25 %",
                        None if mean is None else mean <= SHADOW_MAX_ERROR,
                        "no observed D_T" if mean is None else f"{mean:.0%}, n={len(errors)}"))

    oldest = min((r["enq"] for r in rows), default=None)
    servable = []
    uncovered = 0
    unsupported = 0
    for r in done.values():
        c_f = max(0, r.get("capacity", 0) - r.get("vip_weight", 0))
        weight = max(1, r.get("D_predicted") or 1)
        if r.get("dyn_n", 0) > max(1, c_f // weight):
            unsupported += 1
        if r.get("dyn_n", 0) <= r.get("fixed_n", 0):
            continue
        start, end = r.get("started"), r.get("ts")
        if oldest is None or start is None or start < oldest or end <= start:
            uncovered += 1
            continue
        held = sum(s * h for s, h, _ in segments(rows, start, end)) / (end - start)
        servable.append(r.get("capacity", 0) - held >= weight)
    name = ">= 80 % of dyn_n > fixed_n events servable"
    if uncovered or not done:
        checks.append(check(name, None, f"{uncovered} events outside the log"
                            if done else "no events"))
    elif not servable:
        checks.append(check(name, True, "no event with dyn_n > fixed_n"))
    else:
        share = sum(servable) / len(servable)
        checks.append(check(name, share >= SHADOW_MIN_SERVABLE,
                            f"{share:.0%} of {len(servable)}"))
    checks.append(check("no dyn_n above the supported capacity",
                        None if not done else unsupported == 0, f"{unsupported} events"))
    return checks


# ----------------------------------------------------------------------------- main

def build(directory: Path, trees, capacity: int | None, activated: float | None,
          now: float) -> dict:
    if capacity is None:
        try:
            capacity = json.loads((directory / "lanes.json").read_text(encoding="utf-8"))["capacity"]
        except (OSError, ValueError, KeyError, TypeError):
            capacity = DEFAULT_CAPACITY
    capacity = max(1, int(capacity))
    shadow = sizing.read_jsonl_rows(directory / sizing.SHADOW_FILE)
    if activated is None:  # the first shadow row: the broker records from the day lanes are on
        activated = min((r["ts"] for r in shadow if isinstance(r.get("ts"), (int, float))),
                        default=None)
    since = now - BASELINE_S - WINDOW_S
    if shadow:
        since = min([since] + [r.get("started", now) for r in shadow])
    rows = sizing.load_log(directory, since)
    accept = acceptance(rows, trees, capacity, activated, now)
    eligible = eligibility(shadow, rows, now)
    return {"capacity": capacity, "activated": activated,
            "acceptance": {"result": overall(accept), "checks": accept},
            "auto_eligibility": {"result": overall(eligible), "checks": eligible}}


def render(report: dict) -> str:
    out = [f"tree lanes (capacity {report['capacity']})"]
    for key, title in (("acceptance", "7-day acceptance"),
                       ("auto_eligibility", "shadow -> auto eligibility")):
        out.append(f"{title}: {report[key]['result']}")
        out.extend(f"  {c['status']:<8}{c['name']}: {c['detail']}" for c in report[key]["checks"])
    out.append("lend violations come from log rows, not from the admission counter; "
               "the owner alone switches to auto")
    return "\n".join(out)


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--dir", default=None)
    ap.add_argument("--trees-file", default=None)
    ap.add_argument("--capacity", type=int, default=None)
    ap.add_argument("--activated", default=None, help="ISO 8601 or epoch seconds")
    ap.add_argument("--json", action="store_true")
    args = ap.parse_args(argv)
    activated = None
    if args.activated is not None:
        try:
            activated = sizing.epoch_s(float(args.activated))
        except ValueError:
            activated = sizing.epoch_s(args.activated)
        if activated is None:
            ap.error("--activated is not a date")
    trees = file_trees(Path(args.trees_file)) if args.trees_file else fetch_trees()
    report = build(Path(args.dir) if args.dir else state_dir(), trees, args.capacity, activated,
                   time.time())
    print(json.dumps(report) if args.json else render(report))
    return 0


if __name__ == "__main__":
    sys.exit(main())
