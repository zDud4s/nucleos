#!/usr/bin/env python3
"""Daemon-log health report for the database (spec 2026-12-12-bd-forma-da-carga, item M6).

    python scripts/db_health.py <logs dir> [--days N] [--json]

Reads every `nucleos-core*.log*` file in the directory (streaming, line by line) and reports per
day: `database is locked` count, sqlx slow statements (count, max, p99), the top-10 slow statement
shapes, stall windows (many slow statements logged within one minute), plus, when present, the
lock-hold guard WARNs ("write lock held" with caller and held_ms), checkpoint lines and the daily
db sample (page_count / freelist). Then PASS/FAIL against the spec targets. Parsing is lenient:
unknown or missing lines are skipped, never fatal. Exit code 0 when no target FAILs, 1 otherwise.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from collections import Counter, defaultdict
from datetime import date, timedelta
from pathlib import Path

LOCKED_PER_DAY_MAX = 5
SLOW_PER_DAY_MAX = 50
SLOW_ABSOLUTE_MAX_SECS = 10.0
WRITE_P99_MAX_MS = 100.0
STALL_MIN_STATEMENTS = 10
SHAPE_LEN = 80

TS_RE = re.compile(r"^(\d{4}-\d{2}-\d{2})T(\d{2}):(\d{2})")
STMT_RE = re.compile(r'db\.statement="((?:[^"\\]|\\.)*)"')
SECS_RE = re.compile(r"\belapsed_secs=([0-9.]+)")
ELAPSED_RE = re.compile(r"\belapsed=([0-9.]+)\s*(ns|µs|us|ms|s)\b")
HELD_RE = re.compile(r"held_ms=([0-9.]+)")
CALLER_RE = re.compile(r'caller="?([^"\s,]+)"?')
PAGES_RE = re.compile(r"page_count=(\d+)")
FREE_RE = re.compile(r"freelist(?:_count)?=(\d+)")
CKPT_MS_RE = re.compile(r"(?:duration_ms|elapsed_ms|took_ms)=([0-9.]+)")
UNIT = {"ns": 1e-9, "µs": 1e-6, "us": 1e-6, "ms": 1e-3, "s": 1.0}


def normalize(sql: str) -> str:
    """Collapse whitespace and strip literals so equal shapes group together."""
    sql = sql.replace("\\n", " ").replace("\\t", " ").replace('\\"', '"')
    sql = re.sub(r"'(?:[^']|'')*'", "?", sql)
    sql = re.sub(r"\b\d+(?:\.\d+)?\b", "?", sql)
    sql = re.sub(r"\(\s*\?(?:\s*,\s*\?)+\s*\)", "(?...)", sql)
    return re.sub(r"\s+", " ", sql).strip()[:SHAPE_LEN]


def percentile(values: list[float], q: float) -> float:
    if not values:
        return 0.0
    s = sorted(values)
    idx = min(len(s) - 1, max(0, int(-(-q * len(s) // 1)) - 1))
    return s[idx]


def elapsed_secs(line: str) -> float | None:
    m = SECS_RE.search(line)
    if m:
        return float(m.group(1))
    m = ELAPSED_RE.search(line)
    if m:
        return float(m.group(1)) * UNIT[m.group(2)]
    return None


class Day:
    def __init__(self) -> None:
        self.locked = 0
        self.slow: list[float] = []
        self.shapes: dict[str, list[float]] = defaultdict(list)
        self.minutes: Counter[str] = Counter()
        self.holds: list[float] = []
        self.hold_callers: dict[str, list[float]] = defaultdict(list)
        self.checkpoints: list[str] = []
        self.samples: list[dict] = []


def scan(lines, days: dict[str, Day]) -> None:
    for line in lines:
        m = TS_RE.match(line)
        if not m:
            continue
        day = days.setdefault(m.group(1), Day())
        if "database is locked" in line:
            day.locked += 1
        if "slow statement" in line:
            secs = elapsed_secs(line)
            if secs is not None:
                day.slow.append(secs)
                day.minutes[f"{m.group(2)}:{m.group(3)}"] += 1
                sm = STMT_RE.search(line)
                shape = normalize(sm.group(1)) if sm else "(no statement)"
                day.shapes[shape].append(secs)
        if "write lock held" in line:
            hm = HELD_RE.search(line)
            if hm:
                held = float(hm.group(1))
                cm = CALLER_RE.search(line)
                day.holds.append(held)
                day.hold_callers[cm.group(1) if cm else "(unknown)"].append(held)
        if "checkpoint" in line.lower() and ("WARN" in line or "INFO" in line):
            day.checkpoints.append(line.split(" ", 1)[1].strip()[:160] if " " in line else line[:160])
        pm = PAGES_RE.search(line)
        if pm:
            fm = FREE_RE.search(line)
            day.samples.append({"page_count": int(pm.group(1)), "freelist": int(fm.group(1)) if fm else None})


def log_files(root: Path) -> list[Path]:
    return sorted(p for p in root.iterdir() if p.is_file() and p.name.startswith("nucleos-core"))


def load(root: Path) -> dict[str, Day]:
    days: dict[str, Day] = {}
    for p in log_files(root):
        with open(p, encoding="utf-8", errors="replace") as fh:
            scan(fh, days)
    return days


def summarize(days: dict[str, Day], window: int | None, stall_min: int = STALL_MIN_STATEMENTS) -> dict:
    keys = sorted(days)
    if window and keys:
        last = date.fromisoformat(keys[-1])
        cutoff = (last - timedelta(days=window - 1)).isoformat()
        keys = [k for k in keys if k >= cutoff]
    out_days = {}
    for k in keys:
        d = days[k]
        ranked = sorted(d.shapes.items(), key=lambda kv: (-len(kv[1]), -max(kv[1])))[:10]
        by_max = sorted(d.shapes.items(), key=lambda kv: -max(kv[1]))[:10]
        out_days[k] = {
            "locked": d.locked,
            "slow_count": len(d.slow),
            "slow_max_s": round(max(d.slow, default=0.0), 3),
            "slow_p99_s": round(percentile(d.slow, 0.99), 3),
            "top_by_count": [{"shape": s, "count": len(v), "max_s": round(max(v), 3)} for s, v in ranked],
            "top_by_max": [{"shape": s, "count": len(v), "max_s": round(max(v), 3)} for s, v in by_max],
            "stalls": [{"minute": mm, "slow_statements": n} for mm, n in sorted(d.minutes.items()) if n >= stall_min],
            "hold_count": len(d.holds),
            "hold_p99_ms": round(percentile(d.holds, 0.99), 1) if d.holds else None,
            "hold_top_callers": [
                {"caller": c, "count": len(v), "max_ms": max(v)}
                for c, v in sorted(d.hold_callers.items(), key=lambda kv: -max(kv[1]))[:10]
            ],
            "checkpoints": len(d.checkpoints),
            "db_sample": d.samples[-1] if d.samples else None,
        }
    return {"days": out_days, "targets": evaluate(out_days)}


def evaluate(days: dict) -> list[dict]:
    def worst(key, default=0):
        return max((v[key] for v in days.values()), default=default)

    holds = [v["hold_p99_ms"] for v in days.values() if v["hold_p99_ms"] is not None]
    t = [
        ("database is locked <= %d/day" % LOCKED_PER_DAY_MAX, worst("locked"), worst("locked") <= LOCKED_PER_DAY_MAX),
        ("no statement > %gs" % SLOW_ABSOLUTE_MAX_SECS, worst("slow_max_s"), worst("slow_max_s") <= SLOW_ABSOLUTE_MAX_SECS),
        ("slow statements (>1s) <= %d/day" % SLOW_PER_DAY_MAX, worst("slow_count"), worst("slow_count") <= SLOW_PER_DAY_MAX),
    ]
    out = [{"target": n, "worst": w, "status": "PASS" if ok else "FAIL"} for n, w, ok in t]
    if holds:
        w = max(holds)
        out.append({"target": "write lock hold p99 < %gms" % WRITE_P99_MAX_MS, "worst": w,
                    "status": "PASS" if w < WRITE_P99_MAX_MS else "FAIL"})
    else:
        out.append({"target": "write lock hold p99 < %gms" % WRITE_P99_MAX_MS, "worst": None,
                    "status": "N/A (no 'write lock held' lines yet)"})
    out.append({"target": "pretool hook never waits on the DB for telemetry", "worst": None,
                "status": "N/A (not measurable from logs)"})
    return out


def render(report: dict) -> str:
    L: list[str] = []
    for k, d in report["days"].items():
        L.append(f"== {k}  locked={d['locked']}  slow={d['slow_count']}  max={d['slow_max_s']}s  p99={d['slow_p99_s']}s")
        for label, key in (("top by count", "top_by_count"), ("top by max", "top_by_max")):
            if d[key]:
                L.append(f"  {label}:")
                L += [f"    {e['count']:>5}x max {e['max_s']:>8}s  {e['shape']}" for e in d[key]]
        for s in d["stalls"]:
            L.append(f"  STALL {s['minute']}: {s['slow_statements']} slow statements in one minute")
        if d["hold_count"]:
            L.append(f"  write lock held: {d['hold_count']} lines, p99 {d['hold_p99_ms']} ms")
            L += [f"    {c['count']:>5}x max {c['max_ms']:>8} ms  {c['caller']}" for c in d["hold_top_callers"]]
        if d["checkpoints"]:
            L.append(f"  checkpoint lines: {d['checkpoints']}")
        if d["db_sample"]:
            L.append(f"  db sample: {d['db_sample']}")
    L.append("")
    L.append("Targets:")
    for t in report["targets"]:
        L.append(f"  {t['status']:<8} {t['target']}  (worst: {t['worst']})")
    return "\n".join(L)


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("logs_dir")
    ap.add_argument("--days", type=int, default=None, help="only the last N days present in the logs")
    ap.add_argument("--json", action="store_true")
    ap.add_argument("--stall-min", type=int, default=STALL_MIN_STATEMENTS)
    a = ap.parse_args(argv)
    root = Path(a.logs_dir)
    if not root.is_dir():
        print(f"not a directory: {root}", file=sys.stderr)
        return 2
    report = summarize(load(root), a.days, a.stall_min)
    print(json.dumps(report, indent=2) if a.json else render(report))
    return 1 if any(t["status"] == "FAIL" for t in report["targets"]) else 0


if __name__ == "__main__":
    sys.exit(main())
