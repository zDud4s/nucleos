#!/usr/bin/env python3
"""How much clippy/nextest work re-ran on a source state that had already passed? Read-only.

    python scripts/heavy_reuse_report.py [LOG] [--json]

LOG defaults to ~/.nucleos/heavy/log.jsonl (NUCLEOS_HEAVY_DIR overrides the directory).

For clippy and nextest jobs separately it counts the jobs, the jobs that ran although an earlier
run of the same command on the same source state (the `src_state` tree id heavy.py stamps on its
rows) had already finished with exit 0, and the run/wall seconds those redundant runs cost. Each
redundant run is broken down by the row's `cache` field (why the result cache did not answer),
by whether its cwd is a final-gate tree (postgate-/integration- worktree), by whether its agent
is a verify-unit run (those run in the leaf's own worktree, so the cwd test alone misses them),
by whether the earlier green ran in the same worktree, and by whether its literal argv (with the
per-worktree --target-dir) matched the green one, which the cache key would need.

The command is compared after normalization: program name without extension, the --target-dir
value dropped. A toolchain digest is part of the comparison when a row carries one.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
from datetime import datetime
from pathlib import Path

FAMILIES = ("clippy", "nextest")
# miss_none: no index entry for this worktree+literal argv (first lookup there), see
# heavy_cache._classify_miss. absent: the row carries no cache field.
CACHE_VALUES = ("hit", "miss_src", "miss_toolchain", "miss_env", "miss_none", "skip_failfirst",
                "skip_full", "skip_forced", "uncacheable", "absent")
# Same shape as heavy_cache._FINAL_GATE_TREE, applied to the logged path (no realpath: the
# worktree may be gone by the time the log is read).
_FINAL_GATE_TREE = re.compile(r"/\.nucleos/worktrees/(?:postgate|integration)-[^/]+(?:/|$)")
# Toolchain digest field names a row may carry (none is logged today; kept for when one is).
_TOOLCHAIN_FIELDS = ("toolchain", "toolchain_digest", "toolchain_fp")


def default_log() -> Path:
    base = os.environ.get("NUCLEOS_HEAVY_DIR") or os.path.join(os.path.expanduser("~"),
                                                                ".nucleos", "heavy")
    return Path(base) / "log.jsonl"


def final_gate_tree(worktree) -> bool:
    if not worktree:
        return False
    return _FINAL_GATE_TREE.search(str(worktree).replace("\\", "/") + "/") is not None


def _prog(argv0: str) -> str:
    base = os.path.basename(str(argv0).replace("\\", "/")).lower()
    for ext in (".exe", ".cmd", ".bat", ".ps1"):
        if base.endswith(ext):
            return base[: -len(ext)]
    return base


def family(argv) -> str | None:
    """'clippy' or 'nextest' for cargo clippy / cargo nextest rows, else None."""
    if not isinstance(argv, list) or not argv or _prog(argv[0]) != "cargo":
        return None
    words = [a for a in argv[1:] if isinstance(a, str) and not a.startswith(("-", "+"))]
    if not words:
        return None
    return words[0] if words[0] in FAMILIES else None


def normalize(argv: list) -> tuple:
    """Program name plus the arguments, without the --target-dir value (per-worktree path)."""
    out = [_prog(argv[0])]
    skip = False
    for a in argv[1:]:
        if skip:
            skip = False
            continue
        if a == "--target-dir":
            skip = True
            continue
        if isinstance(a, str) and a.startswith("--target-dir="):
            continue
        out.append(a)
    return tuple(out)


def _time(s) -> float | None:
    if not s:
        return None
    try:
        return datetime.strptime(str(s), "%Y-%m-%dT%H:%M:%S%z").timestamp()
    except ValueError:
        return None


def _toolchain(row: dict):
    for k in _TOOLCHAIN_FIELDS:
        if row.get(k) is not None:
            return json.dumps(row[k], sort_keys=True)
    return None


def load(path: Path) -> list[dict]:
    rows = []
    with open(path, encoding="utf-8", errors="replace") as fh:
        for line in fh:
            line = line.strip()
            if not line:
                continue
            try:
                row = json.loads(line)
            except ValueError:
                continue
            if isinstance(row, dict):
                rows.append(row)
    return rows


def _bucket() -> dict:
    return {"jobs": 0, "run_s": 0.0, "wall_s": 0.0}


def _add(b: dict, run_s: float, wall_s: float) -> None:
    b["jobs"] += 1
    b["run_s"] += run_s
    b["wall_s"] += wall_s


def analyze(rows: list[dict]) -> dict:
    """Per family: totals, redundant-green runs and their breakdowns."""
    jobs = []
    for row in rows:
        fam = family(row.get("argv"))
        if fam is None:
            continue
        start = _time(row.get("ts"))
        end = _time(row.get("end"))
        run_s = float(row.get("run_s") or 0.0)
        wall_s = (end - start) if (start is not None and end is not None) else run_s
        jobs.append({"fam": fam, "row": row, "start": start, "end": end,
                     "run_s": run_s, "wall_s": max(0.0, wall_s)})
    # Chronological by start; a run counts as redundant only when an earlier green had finished.
    jobs.sort(key=lambda j: (j["start"] is None, j["start"] or 0.0))

    report = {}
    for fam in FAMILIES:
        report[fam] = {
            "total": _bucket(), "no_src_state": 0, "hits": 0, "hit_saved_s": 0.0,
            "by_cache_all": {}, "redundant": _bucket(),
            "redundant_by_cache": {}, "redundant_final_gate": _bucket(),
            "redundant_by_cache_final_gate": {}, "redundant_verify_unit_agent": _bucket(),
            "redundant_same_worktree": _bucket(),
            "redundant_other_worktree": _bucket(), "redundant_exact_argv": _bucket(),
            "redundant_argv_differs": _bucket(),
        }
    greens: dict[tuple, list[dict]] = {}
    for j in jobs:
        row, rep = j["row"], report[j["fam"]]
        cache = row.get("cache") or "absent"
        _add(rep["total"], j["run_s"], j["wall_s"])
        rep["by_cache_all"].setdefault(cache, _bucket())
        _add(rep["by_cache_all"][cache], j["run_s"], j["wall_s"])
        if cache == "hit":
            # Answered from the cache: nothing ran, so it is not a redundant run.
            rep["hits"] += 1
            rep["hit_saved_s"] += float(row.get("cache_saved_s") or 0.0)
        state = row.get("src_state")
        if not state:
            rep["no_src_state"] += 1
            continue
        argv = row.get("argv") or []
        key = (j["fam"], state, normalize(argv), _toolchain(row))
        earlier = [g for g in greens.get(key, ())
                   if g["end"] is None or j["start"] is None or g["end"] <= j["start"]]
        if earlier and cache != "hit":
            final = final_gate_tree(row.get("worktree"))
            _add(rep["redundant"], j["run_s"], j["wall_s"])
            rep["redundant_by_cache"].setdefault(cache, _bucket())
            _add(rep["redundant_by_cache"][cache], j["run_s"], j["wall_s"])
            if final:
                _add(rep["redundant_final_gate"], j["run_s"], j["wall_s"])
                rep["redundant_by_cache_final_gate"].setdefault(cache, _bucket())
                _add(rep["redundant_by_cache_final_gate"][cache], j["run_s"], j["wall_s"])
            if str(row.get("agent") or "").startswith("verify-unit"):
                _add(rep["redundant_verify_unit_agent"], j["run_s"], j["wall_s"])
            wt = row.get("worktree")
            same_wt = any(g["row"].get("worktree") == wt for g in earlier)
            _add(rep["redundant_same_worktree" if same_wt else "redundant_other_worktree"],
                 j["run_s"], j["wall_s"])
            exact = any(list(g["row"].get("argv") or []) == list(argv) for g in earlier)
            _add(rep["redundant_exact_argv" if exact else "redundant_argv_differs"],
                 j["run_s"], j["wall_s"])
        if row.get("exit") == 0:
            greens.setdefault(key, []).append(j)
    return report


def _fmt(b: dict) -> str:
    return f"{b['jobs']:5d} jobs  run {b['run_s'] / 3600:7.2f} h  wall {b['wall_s'] / 3600:7.2f} h"


def render(report: dict) -> str:
    lines = []
    for fam in FAMILIES:
        r = report[fam]
        lines.append(f"== {fam}")
        lines.append(f"  total                  {_fmt(r['total'])}")
        lines.append(f"  without src_state      {r['no_src_state']:5d} jobs (not judged)")
        lines.append(f"  cache hits             {r['hits']:5d} jobs  saved "
                     f"{r['hit_saved_s'] / 3600:.2f} h")
        lines.append("  all jobs by cache field:")
        for c in sorted(r["by_cache_all"], key=lambda c: -r["by_cache_all"][c]["run_s"]):
            lines.append(f"    {c:20s} {_fmt(r['by_cache_all'][c])}")
        lines.append(f"  REDUNDANT (green before){_fmt(r['redundant'])}")
        # Known values first, then any value the log carries that this list does not know.
        extra = sorted(c for c in r["redundant_by_cache"] if c not in CACHE_VALUES)
        for c in list(CACHE_VALUES) + extra:
            if c in r["redundant_by_cache"]:
                lines.append(f"    {c:20s} {_fmt(r['redundant_by_cache'][c])}")
        lines.append(f"    final-gate tree      {_fmt(r['redundant_final_gate'])}")
        for c, b in sorted(r["redundant_by_cache_final_gate"].items()):
            lines.append(f"      {c:18s} {_fmt(b)}")
        lines.append(f"    verify-unit agent    {_fmt(r['redundant_verify_unit_agent'])}")
        lines.append(f"    green in same wt     {_fmt(r['redundant_same_worktree'])}")
        lines.append(f"    green in other wt    {_fmt(r['redundant_other_worktree'])}")
        lines.append(f"    literal argv equal   {_fmt(r['redundant_exact_argv'])}")
        lines.append(f"    argv differs (tdir)  {_fmt(r['redundant_argv_differs'])}")
    return "\n".join(lines)


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("log", nargs="?", default=None, help="log.jsonl path")
    ap.add_argument("--json", action="store_true", help="print the report as JSON")
    args = ap.parse_args(argv)
    path = Path(args.log) if args.log else default_log()
    if not path.is_file():
        print(f"heavy_reuse_report: no log at {path}", file=sys.stderr)
        return 1
    report = analyze(load(path))
    print(json.dumps(report, indent=2, sort_keys=True) if args.json else render(report))
    return 0


if __name__ == "__main__":
    sys.exit(main())
