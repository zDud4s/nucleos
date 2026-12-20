#!/usr/bin/env python3
"""Replay scripts/gate-impact.py over the real history (F1 acceptance of the impact-gate design).

Part 1, the four combination cases that went red after a merge although both sides were green:
  migrations 0426, the MODULE_MAP 300-char cap (7ce61f7ff x 89611762b), phone-css
  (c22a4c1e3 x 89611762b), module_map (59b10a494 + d1295c2b3). Each must come out non-independent
  in the group that went red.
Part 2, the green branch re-gates: consecutive gate units of one worktree where the only thing that
  changed between the two trees is what master landed in between (an8.py's "master-only"). The
  classifier must prove independence for as many of them as it can; target >= 40%.

Units come from a units.json (the gpl analysis: w, s = tree id, t0, red, stage, cpu); --units or
$NUCLEOS_GATE_UNITS. Trees that are no longer in the object store are counted as not independent.
Nothing here writes to the D5 log.

Run:  python scripts/gate-impact-replay.py [--root DIR] [--units FILE] [--master master]
                                           [--no-gate-diff] [--json]
"""
import argparse
import datetime as dt
import importlib.util
import json
import os
import subprocess
import sys
from collections import defaultdict
from pathlib import Path

HERE = Path(__file__).resolve().parent
_spec = importlib.util.spec_from_file_location("gate_impact", HERE / "gate-impact.py")
gi = importlib.util.module_from_spec(_spec)
sys.modules["gate_impact"] = gi
_spec.loader.exec_module(gi)

DEFAULT_UNITS = "C:/nucleos-dev/scratch/_an/gpl/units.json"

# b / m: the commits whose own diff makes up each side. red: groups of which at least one must come
# out non-independent for the case to count as caught.
CASES = [
    {"name": "migrations-0426", "red": ["core"],
     "b": ["248d944c7", "c0ac9ab42", "c20101725"], "m": ["979eaa4ee"]},
    {"name": "module-map-300-cap", "red": ["core", "hooks"], "b": ["89611762b"], "m": ["7ce61f7ff"]},
    {"name": "phone-css", "red": ["shell"], "b": ["89611762b"], "m": ["c22a4c1e3"]},
    {"name": "module-map-push", "red": ["core", "hooks", "shell"], "b": ["59b10a494"], "m": ["d1295c2b3"]},
]


def git(root, *args):
    r = subprocess.run(["git", "-C", root, *args], capture_output=True, text=True, timeout=300)
    if r.returncode != 0:
        raise RuntimeError(r.stderr.strip())
    return r.stdout


def commit_changes(root, shas):
    out = []
    for sha in shas:
        out += gi.parse_name_status(git(root, "diff-tree", "-r", "-M", "--name-status", sha + "^1", sha))
    return out


def run_case(root, case, use_gate_diff):
    try:
        b, m = commit_changes(root, case["b"]), commit_changes(root, case["m"])
    except RuntimeError as e:
        return {"name": case["name"], "caught": False, "error": str(e), "verdicts": {}}
    verdicts = gi.classify_repo(root, b, m, use_gate_diff=use_gate_diff)
    if "*" in verdicts:
        caught = verdicts["*"]["verdict"] != gi.INDEPENDENT
    else:
        caught = any(verdicts.get(g, {}).get("verdict") != gi.INDEPENDENT for g in case["red"])
    return {"name": case["name"], "caught": caught, "red": case["red"],
            "verdicts": {g: (v["verdict"], v["layer"]) for g, v in verdicts.items()}}


def master_commits(root, master, since):
    """[(utc 'YYYY-mm-ddTHH:MM:SS', set(files))] for master since the given date."""
    out, cur = [], None
    for line in git(root, "log", master, "--since=" + since, "--name-only", "--format=tformat:@@%aI").splitlines():
        if line.startswith("@@"):
            when = dt.datetime.fromisoformat(line[2:]).astimezone(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%S")
            cur = (when, set())
            out.append(cur)
        elif line and cur:
            cur[1].add(line)
    return out


def base_tree(root, master, t0):
    return git(root, "log", "-1", "--until=" + t0[:19] + "+0000", "--format=%T", master).strip()


def greens(root, units_path, master):
    """Master-only re-gates after a green gate: [(prev unit, unit, M changes)]."""
    units = [u for u in json.load(open(units_path, encoding="utf8")) if u.get("gate")]
    by = defaultdict(list)
    for u in units:
        by[u["w"]].append(u)
    commits = master_commits(root, master, "2026-12-15")
    out = []
    for v in by.values():
        v.sort(key=lambda u: u["t0"])
        for p, u in zip(v, v[1:]):
            if p.get("red"):
                continue
            try:
                d = gi.parse_name_status(git(root, "diff-tree", "-r", "-M", "--name-status", p["s"], u["s"]))
            except RuntimeError:
                continue
            if not d:
                continue
            lo = (dt.datetime.strptime(p["t0"][:19], "%Y-%m-%dT%H:%M:%S") - dt.timedelta(hours=1)).strftime("%Y-%m-%dT%H:%M:%S")
            landed = set().union(*[f for t, f in commits if lo <= t <= u["t0"][:19]]) if commits else set()
            if all(c.path in landed for c in d):
                out.append((p, u, d))
    return out


def run_greens(root, units_path, master, use_gate_diff):
    rows = []
    for p, u, m in greens(root, units_path, master):
        try:
            b = gi.parse_name_status(git(root, "diff-tree", "-r", "-M", "--name-status",
                                         base_tree(root, master, p["t0"]), p["s"]))
            verdicts = gi.classify_repo(root, b, m, use_gate_diff=use_gate_diff)
        except RuntimeError as e:
            verdicts = {"*": {"verdict": gi.UNKNOWN, "layer": "global", "reason": str(e)}}
        rows.append({"w": u["w"], "t0": u["t0"], "cpu": u.get("cpu", 0),
                     "verdicts": {g: v["verdict"] for g, v in verdicts.items()}})
    return rows


def summarize(rows):
    n = len(rows)
    strict = sum(1 for r in rows if r["verdicts"] and all(v == gi.INDEPENDENT for v in r["verdicts"].values()))
    core = sum(1 for r in rows if r["verdicts"].get("core") == gi.INDEPENDENT)
    cpu = sum(r["cpu"] for r in rows)
    saved = sum(r["cpu"] for r in rows if r["verdicts"].get("core") == gi.INDEPENDENT)
    return {"regates": n, "strict_independent": strict, "core_independent": core,
            "strict_pct": round(100.0 * strict / n, 1) if n else 0.0,
            "core_pct": round(100.0 * core / n, 1) if n else 0.0,
            "core_cpu_saved_pct": round(100.0 * saved / cpu, 1) if cpu else 0.0}


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--root", default=str(HERE.parent))
    ap.add_argument("--units", default=os.environ.get("NUCLEOS_GATE_UNITS", DEFAULT_UNITS))
    ap.add_argument("--master", default="master")
    ap.add_argument("--no-gate-diff", action="store_true")
    ap.add_argument("--json", action="store_true")
    a = ap.parse_args(argv)
    use_gd = not a.no_gate_diff
    cases = [run_case(a.root, c, use_gd) for c in CASES]
    rows = run_greens(a.root, a.units, a.master, use_gd) if os.path.exists(a.units) else []
    result = {"cases": cases, "greens": summarize(rows), "green_rows": rows}
    if a.json:
        json.dump(result, sys.stdout, indent=2)
        print()
    else:
        for c in cases:
            print("%-20s %s  %s%s" % (c["name"], "CAUGHT" if c["caught"] else "MISSED", c["verdicts"],
                                       "  error: " + c["error"] if c.get("error") else ""))
        print("greens:", json.dumps(result["greens"]))
    return 0 if all(c["caught"] for c in cases) else 1


if __name__ == "__main__":
    sys.exit(main())
