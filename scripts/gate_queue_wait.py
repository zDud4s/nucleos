#!/usr/bin/env python3
"""Queue wait of the verify gate, p50/p90 by outcome (spec 2026-11-09-arvores-autonomia, A7 and criterion 19).

Read-only over the daemon database. A unit's wait is `started_at - enqueued_ms` of its `verify_runs`
row (origin `verify`). Rows are grouped by status: green (`passed`), red (`failed`) and `errored`.
Baseline before the change (2026-11-05 on): p50 1317 s green, 2082 s red, p90 up to 4785 s; 35% of
resolved requests `errored`, nearly all on the 1800 s ceiling. Criterion 19 holds when the new p50
is below that baseline.

Method: run the script on a window after delivery and on the previous window of equal length
(--days N, default 7; or --since ISO); the last line is JSON. The p50 per priority is printed too,
so a fix's re-gate wait (higher priority) can be compared with a new branch gate's (criterion 29).

Usage: python scripts/gate_queue_wait.py [--db PATH] [--days N | --since ISO]
"""
import argparse
import json
import os
import sqlite3
import sys
from datetime import datetime, timedelta, timezone

DEFAULT_DB = os.path.join(
    os.environ.get("LOCALAPPDATA", ""), "nucleos", "NucleOS", "data", "nucleos.db"
)
BASELINE_P50_S = {"passed": 1317, "failed": 2082}
OUTCOMES = {"passed": "green", "failed": "red", "errored": "errored"}


def parse_ts(text):
    try:
        dt = datetime.fromisoformat(str(text).replace("Z", "+00:00"))
    except ValueError:
        return None
    return dt if dt.tzinfo else dt.replace(tzinfo=timezone.utc)


def percentile(values, q):
    if not values:
        return None
    xs = sorted(values)
    k = (len(xs) - 1) * q
    lo = int(k)
    hi = min(lo + 1, len(xs) - 1)
    return round(xs[lo] + (xs[hi] - xs[lo]) * (k - lo), 1)


def waits(conn, since, until):
    """Wait seconds per status and per priority, for runs that started inside the window."""
    out = {}
    rows = conn.execute(
        "SELECT status, priority, enqueued_ms, started_at FROM verify_runs "
        "WHERE origin = 'verify' AND enqueued_ms IS NOT NULL AND started_at IS NOT NULL "
        "AND status IN ('passed','failed','errored')"
    )
    for status, priority, enq_ms, started in rows:
        st = parse_ts(started)
        if st is None or not (since <= st < until):
            continue
        wait = st.timestamp() - enq_ms / 1000
        if wait < 0:
            continue
        out.setdefault(status, {}).setdefault(priority, []).append(wait)
    return out


def summarize(by_status):
    res = {}
    for status, by_prio in by_status.items():
        allw = [w for ws in by_prio.values() for w in ws]
        base = BASELINE_P50_S.get(status)
        p50 = percentile(allw, 0.5)
        res[OUTCOMES[status]] = {
            "n": len(allw),
            "p50_s": p50,
            "p90_s": percentile(allw, 0.9),
            "baseline_p50_s": base,
            "below_baseline": None if base is None or p50 is None else p50 < base,
            "by_priority_p50_s": {str(p): percentile(ws, 0.5) for p, ws in sorted(by_prio.items())},
        }
    return res


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--db", default=DEFAULT_DB)
    g = ap.add_mutually_exclusive_group()
    g.add_argument("--days", type=float, default=7)
    g.add_argument("--since", help="ISO timestamp; overrides --days")
    a = ap.parse_args(argv)
    until = datetime.now(timezone.utc)
    since = parse_ts(a.since) if a.since else until - timedelta(days=a.days)
    if since is None:
        print(f"bad --since: {a.since}", file=sys.stderr)
        return 2
    conn = sqlite3.connect(f"file:{a.db}?mode=ro", uri=True, timeout=5)
    res = summarize(waits(conn, since, until))
    for name, r in res.items():
        print(f"{name:8} n={r['n']} p50={r['p50_s']} s p90={r['p90_s']} s baseline p50={r['baseline_p50_s']}")
    print(json.dumps({"since": since.isoformat(), "until": until.isoformat(), "outcomes": res}))
    return 0


if __name__ == "__main__":
    sys.exit(main())
