#!/usr/bin/env python3
"""Rate of tree jobs closed without owner intervention (spec 2026-11-09-arvores-autonomia, criterion 31).

Read-only over the daemon database. A tree job is "terminated" when `tree_jobs.state` is not `open`
and `updated_at` falls in the window; it is "without intervention" when none of its decisions
(`decisions.tree_id = tree_jobs.id`) carries an owner answer. An owner answer is a decision with a
non-null `answer` whose `origin` is not in --machine-origins (default: auto_default, agent).
`driver` and `shell` count as the owner: both are an owner-side session answering.

Also reports blocked/failed nodes (`work_nodes.tree_job_id`) of the terminated jobs against their total.

Usage: python scripts/tree_autonomy_rate.py [--db PATH] [--days N | --since ISO] [--machine-origins a,b]
       python scripts/tree_autonomy_rate.py self-check-ab [--log PATH] [--db PATH] [--days N | --since ISO]
The second form judges the leaf self-check A/B (see SELF_CHECK_AB_DOC below). It lives in this file
because nucleos.tests.yaml already claims it, and a new script would need a claim of its own.
"""
import argparse
import json
import math
import os
import random
import sqlite3
import sys
from datetime import datetime, timedelta, timezone

DEFAULT_DB = os.path.join(
    os.environ.get("LOCALAPPDATA", ""), "nucleos", "NucleOS", "data", "nucleos.db"
)
MACHINE_ORIGINS = ("auto_default", "agent")


def connect_ro(path):
    uri = "file:" + path.replace("\\", "/") + "?mode=ro"
    return sqlite3.connect(uri, uri=True)


def measure(conn, since_iso, machine_origins=MACHINE_ORIGINS):
    jobs = conn.execute(
        "SELECT id FROM tree_jobs WHERE state <> 'open' AND updated_at >= ?", (since_iso,)
    ).fetchall()
    ids = [r[0] for r in jobs]
    marks = ",".join("?" * len(ids)) or "NULL"
    intervened = set()
    if ids:
        orig = ",".join("?" * len(machine_origins)) or "NULL"
        rows = conn.execute(
            f"SELECT DISTINCT tree_id FROM decisions WHERE tree_id IN ({marks}) "
            f"AND answer IS NOT NULL AND COALESCE(origin, '') NOT IN ({orig})",
            (*ids, *machine_origins),
        ).fetchall()
        intervened = {r[0] for r in rows}
    nodes = {"total": 0, "blocked": 0, "failed": 0}
    if ids:
        for status, n in conn.execute(
            f"SELECT status, COUNT(*) FROM work_nodes WHERE tree_job_id IN ({marks}) GROUP BY status",
            ids,
        ):
            nodes["total"] += n
            if status in ("blocked", "failed"):
                nodes[status] = n
    terminated = len(ids)
    autonomous = terminated - len(intervened)
    return {
        "since": since_iso,
        "terminated_jobs": terminated,
        "without_intervention": autonomous,
        "rate": round(autonomous / terminated, 4) if terminated else None,
        "nodes_total": nodes["total"],
        "nodes_blocked": nodes["blocked"],
        "nodes_failed": nodes["failed"],
    }


def rate_main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--db", default=DEFAULT_DB)
    g = ap.add_mutually_exclusive_group()
    g.add_argument("--days", type=float, default=7)
    g.add_argument("--since", help="ISO timestamp; overrides --days")
    ap.add_argument("--machine-origins", default=",".join(MACHINE_ORIGINS))
    a = ap.parse_args(argv)
    since = a.since or (datetime.now(timezone.utc) - timedelta(days=a.days)).isoformat()
    origins = tuple(o for o in a.machine_origins.split(",") if o)
    res = measure(connect_ro(a.db), since, origins)
    print(f"window since {res['since']}")
    print(f"terminated jobs       {res['terminated_jobs']}")
    print(f"without intervention  {res['without_intervention']}  (rate {res['rate']})")
    print(
        f"nodes blocked+failed  {res['nodes_blocked']}+{res['nodes_failed']} of {res['nodes_total']}"
    )
    print(json.dumps(res))
    return 0


# Leaf self-check A/B

SELF_CHECK_AB_DOC = """Judge the live A/B of the leaf self-check (`autonomy.leaf_self_check`) by its four pre-registered criteria.

Read-only. Reads the heavy-work broker log (~/.nucleos/heavy/log.jsonl, one JSON record per heavy
command) and, for the outcome of each leaf, the daemon database (`work_nodes.status`).

Arms are inferred from the log: a leaf (`agent` = `leaf-<node id>`) that ran a self-check
(`cargo check|clippy ... --tests`) is treated; any other leaf seen in the log is control.

  1. Gain:   G >= 3C. G = self-check reds later fixed by the same leaf (a green check after a red
             one) x 57 min (the cost of a red reaching the gate). C = self-check wall time (queue
             wait + run) + gate slowdown x the self-checks that overlapped a gate.
  2. False positives <= 1/8 of treated leaves. A false positive, counted conservatively, is a
             treated leaf whose last self-check was red and that did not close `done` (the check
             either cost it the node or flagged what the gate later let through).
  3. Latency: p90 of (queue wait + run) <= 10 min and exit 75 (broker timeout) <= 10% of checks.
  4. Gate slowdown <= 5%, or a bootstrap 95% interval that holds zero. Slowdown per concurrent
             check = (mean gate run with an overlapping check / mean without - 1) / mean overlap.

A criterion with fewer than 5 samples is inconclusive. Review rule: if the gate's mean slot wait
rose more than 10% against the previous window of the same length, or the gate red rate did not
fall, the self-check goes off (the owner sets `autonomy.leaf_self_check: false` in speed.yaml).

Usage: python scripts/tree_autonomy_rate.py self-check-ab [--log PATH] [--db PATH] [--days N | --since ISO]
Always exits 0; the verdict is in the output (`keep`, `off` or `inconclusive`).
"""

DEFAULT_LOG = os.path.join(os.path.expanduser("~"), ".nucleos", "heavy", "log.jsonl")
RED_COST_MIN = 57
MIN_SAMPLES = 5
TIMEOUT_EXIT = 75


def parse_ts(text):
    """A log timestamp (`2026-12-08T21:48:38+0000`, or ISO with a colon offset) as an aware datetime."""
    if not text:
        return None
    try:
        return datetime.strptime(text, "%Y-%m-%dT%H:%M:%S%z")
    except ValueError:
        try:
            parsed = datetime.fromisoformat(text.replace("Z", "+00:00"))
        except ValueError:
            return None
        return parsed if parsed.tzinfo else parsed.replace(tzinfo=timezone.utc)


def read_log(path):
    records = []
    try:
        with open(path, encoding="utf-8", errors="replace") as handle:
            for line in handle:
                line = line.strip()
                if not line:
                    continue
                try:
                    record = json.loads(line)
                except ValueError:
                    continue
                if isinstance(record, dict):
                    records.append(record)
    except FileNotFoundError:
        pass
    return records


def argv_of(record):
    argv = record.get("argv")
    return [str(a) for a in argv] if isinstance(argv, list) else []


def is_gate(record):
    return any(a.replace("\\", "/").endswith("gates.sh") for a in argv_of(record))


def is_check(record):
    """A leaf's self-check: `cargo check|clippy ... --tests` run by a `leaf-*` agent."""
    argv = argv_of(record)
    agent = record.get("agent") or ""
    if not agent.startswith("leaf-") or len(argv) < 2:
        return False
    program = argv[0].replace("\\", "/").rsplit("/", 1)[-1].lower()
    return program in ("cargo", "cargo.exe") and argv[1] in ("check", "clippy") and "--tests" in argv


def num(record, key):
    value = record.get(key)
    return float(value) if isinstance(value, (int, float)) else 0.0


def wall_s(record):
    return num(record, "wait_queue_s") + num(record, "run_s")


def span(record):
    start = parse_ts(record.get("ts"))
    end = parse_ts(record.get("end"))
    if start is None:
        return None
    if end is None:
        end = start + timedelta(seconds=wall_s(record))
    return start, end


def in_window(record, since, until=None):
    start = parse_ts(record.get("ts"))
    return start is not None and start >= since and (until is None or start < until)


def is_red(record):
    return record.get("exit") not in (0, TIMEOUT_EXIT, None)


def percentile(values, q):
    if not values:
        return None
    ordered = sorted(values)
    rank = max(0, math.ceil(q * len(ordered)) - 1)
    return ordered[rank]


def mean(values):
    return sum(values) / len(values) if values else None


def by_agent(checks):
    grouped = {}
    for record in sorted(checks, key=lambda r: r.get("ts") or ""):
        grouped.setdefault(record["agent"], []).append(record)
    return grouped


def caught_reds(checks):
    """Reds the leaf fixed before the gate: a red self-check followed by a later green one."""
    caught = 0
    for runs in by_agent(checks).values():
        pending = 0
        for record in runs:
            if is_red(record):
                pending += 1
            elif record.get("exit") == 0 and pending:
                caught += pending
                pending = 0
    return caught


def overlaps(a, b):
    return a is not None and b is not None and a[0] < b[1] and b[0] < a[1]


def gate_overlap(gates, checks):
    """`[(gate run_s, checks overlapping it)]` for every gate."""
    spans = [span(c) for c in checks]
    return [(num(g, "run_s"), sum(1 for s in spans if overlaps(span(g), s))) for g in gates]


def slowdown_of(pairs):
    loaded = [run for run, k in pairs if k > 0]
    idle = [run for run, k in pairs if k == 0]
    if not loaded or not idle or not mean(idle):
        return None
    k_mean = mean([k for _, k in pairs if k > 0])
    return (mean(loaded) / mean(idle) - 1) / k_mean


def bootstrap_ci(pairs, rounds=1000, seed=7):
    rng = random.Random(seed)
    values = []
    for _ in range(rounds):
        sample = [pairs[rng.randrange(len(pairs))] for _ in pairs]
        value = slowdown_of(sample)
        if value is not None:
            values.append(value)
    if not values:
        return None
    values.sort()
    return values[int(0.025 * (len(values) - 1))], values[int(0.975 * (len(values) - 1))]


def node_statuses(conn, ids):
    if conn is None or not ids:
        return {}
    marks = ",".join("?" * len(ids))
    return dict(conn.execute(f"SELECT id, status FROM work_nodes WHERE id IN ({marks})", list(ids)).fetchall())


def gate_review(records, since, until):
    """Gate slot wait and red rate in [since, until) against the previous window of the same length."""
    length = until - since
    now = [r for r in records if is_gate(r) and in_window(r, since, until)]
    before = [r for r in records if is_gate(r) and in_window(r, since - length, since)]

    def stats(gates):
        return {
            "gates": len(gates),
            "mean_wait_slot_s": mean([num(g, "wait_slot_s") for g in gates]),
            "red_rate": mean([1.0 if is_red(g) else 0.0 for g in gates]),
        }

    current, previous = stats(now), stats(before)
    off = None
    if current["gates"] >= MIN_SAMPLES and previous["gates"] >= MIN_SAMPLES:
        wait_up = (
            previous["mean_wait_slot_s"] is not None
            and current["mean_wait_slot_s"] is not None
            and current["mean_wait_slot_s"] > 1.10 * previous["mean_wait_slot_s"]
            and current["mean_wait_slot_s"] > 0
        )
        reds_not_down = current["red_rate"] >= previous["red_rate"]
        off = bool(wait_up or reds_not_down)
    return {"current": current, "previous": previous, "turn_off": off}


def judge(records, since, until=None, conn=None):
    until = until or datetime.now(timezone.utc)
    window = [r for r in records if in_window(r, since, until)]
    checks = [r for r in window if is_check(r)]
    gates = [r for r in window if is_gate(r)]
    treated = sorted({c["agent"] for c in checks})
    control = sorted({r.get("agent") for r in window if (r.get("agent") or "").startswith("leaf-")} - set(treated))

    pairs = gate_overlap(gates, checks)
    slowdown = slowdown_of(pairs)
    ci = bootstrap_ci(pairs) if slowdown is not None else None
    overlapping_checks = sum(1 for c in checks if any(overlaps(span(c), span(g)) for g in gates))
    gate_mean_min = (mean([num(g, "run_s") for g in gates]) or 0) / 60
    slowdown_min = max(slowdown or 0.0, 0.0) * gate_mean_min * overlapping_checks

    caught = caught_reds(checks)
    gain = caught * RED_COST_MIN
    cost = sum(wall_s(c) for c in checks) / 60 + slowdown_min
    c1 = None if len(checks) < MIN_SAMPLES else gain >= 3 * cost

    statuses = node_statuses(conn, [a[len("leaf-"):] for a in treated])
    false_pos = None
    if conn is not None:
        false_pos = 0
        for agent, runs in by_agent(checks).items():
            status = statuses.get(agent[len("leaf-"):])
            if is_red(runs[-1]) and status is not None and status != "done":
                false_pos += 1
    fp_rate = false_pos / len(treated) if false_pos is not None and treated else None
    c2 = None if fp_rate is None or len(treated) < MIN_SAMPLES else fp_rate <= 1 / 8

    walls = [wall_s(c) for c in checks]
    p90 = percentile(walls, 0.9)
    timeouts = sum(1 for c in checks if c.get("exit") == TIMEOUT_EXIT)
    timeout_share = timeouts / len(checks) if checks else None
    c3 = None if len(checks) < MIN_SAMPLES else (p90 <= 600 and timeout_share <= 0.10)

    loaded = sum(1 for _, k in pairs if k > 0)
    c4 = None
    if loaded >= MIN_SAMPLES and len(pairs) - loaded >= MIN_SAMPLES and slowdown is not None:
        c4 = slowdown <= 0.05 or (ci is not None and ci[0] <= 0 <= ci[1])

    review = gate_review(records, since, until)
    verdicts = [c1, c2, c3, c4]
    if any(v is False for v in verdicts) or review["turn_off"]:
        verdict = "off"
    elif all(v is True for v in verdicts) and review["turn_off"] is False:
        verdict = "keep"
    else:
        verdict = "inconclusive"
    return {
        "since": since.isoformat(),
        "until": until.isoformat(),
        "treated_leaves": len(treated),
        "control_leaves": len(control),
        "checks": len(checks),
        "gates": len(gates),
        "c1_gain": {"caught_reds": caught, "gain_min": gain, "cost_min": round(cost, 2), "pass": c1},
        "c2_false_positives": {
            "count": false_pos,
            "rate": None if fp_rate is None else round(fp_rate, 4),
            "pass": c2,
        },
        "c3_latency": {
            "p90_s": p90,
            "timeouts": timeouts,
            "timeout_share": None if timeout_share is None else round(timeout_share, 4),
            "pass": c3,
        },
        "c4_gate_slowdown": {
            "slowdown_per_check": None if slowdown is None else round(slowdown, 4),
            "ci95": None if ci is None else [round(ci[0], 4), round(ci[1], 4)],
            "gates_with_check": loaded,
            "gates_without": len(pairs) - loaded,
            "pass": c4,
        },
        "review": review,
        "verdict": verdict,
    }


def connect_ro_or_none(path):
    if not path or not os.path.isfile(path):
        return None
    return sqlite3.connect("file:" + path.replace("\\", "/") + "?mode=ro", uri=True)


def self_check_ab_main(argv=None):
    ap = argparse.ArgumentParser(
        prog="tree_autonomy_rate.py self-check-ab", description=SELF_CHECK_AB_DOC.splitlines()[0]
    )
    ap.add_argument("--log", default=DEFAULT_LOG)
    ap.add_argument("--db", default=DEFAULT_DB)
    g = ap.add_mutually_exclusive_group()
    g.add_argument("--days", type=float, default=7)
    g.add_argument("--since", help="ISO timestamp; overrides --days")
    a = ap.parse_args(argv)
    until = datetime.now(timezone.utc)
    since = parse_ts(a.since) if a.since else until - timedelta(days=a.days)
    if since is None:
        print(f"bad --since: {a.since}", file=sys.stderr)
        return 0
    res = judge(read_log(a.log), since, until, connect_ro_or_none(a.db))
    print(f"window {res['since']} .. {res['until']}")
    print(f"leaves treated {res['treated_leaves']}, control {res['control_leaves']}; checks {res['checks']}, gates {res['gates']}")
    c1, c2, c3, c4 = res["c1_gain"], res["c2_false_positives"], res["c3_latency"], res["c4_gate_slowdown"]
    print(f"1 gain        G {c1['gain_min']} min vs 3C {round(3 * c1['cost_min'], 2)} min  pass={c1['pass']}")
    print(f"2 false pos   {c2['count']} (rate {c2['rate']}, max 0.125)  pass={c2['pass']}")
    print(f"3 latency     p90 {c3['p90_s']} s (max 600), exit 75 share {c3['timeout_share']} (max 0.1)  pass={c3['pass']}")
    print(f"4 gate        slowdown {c4['slowdown_per_check']} per check, ci95 {c4['ci95']}  pass={c4['pass']}")
    rv = res["review"]
    print(
        f"review        gate slot wait {rv['previous']['mean_wait_slot_s']} -> {rv['current']['mean_wait_slot_s']} s, "
        f"red rate {rv['previous']['red_rate']} -> {rv['current']['red_rate']}  turn_off={rv['turn_off']}"
    )
    print(f"verdict       {res['verdict']}")
    print(json.dumps(res))
    return 0


def main(argv=None):
    argv = sys.argv[1:] if argv is None else list(argv)
    if argv[:1] == ["self-check-ab"]:
        return self_check_ab_main(argv[1:])
    return rate_main(argv)


if __name__ == "__main__":
    sys.exit(main())
