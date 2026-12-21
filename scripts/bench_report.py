#!/usr/bin/env python3
"""Benchmark metrics collector (spec 2026-12-20-benchmark-projeto-externo-design, "Decisao 4").

Reads `nucleos.db` read-only and, for one `project_id`, writes `<out>/<label>.json`, appends one row
to `<out>/runs.csv` and one row per work node to `<out>/nodes.csv`.

Every metric is its own function and is tolerant: a missing table, column or JSON path makes the value
null and adds a line to the report's `gaps` list saying why. Nothing here raises on a thin schema.

Price table (`--price-table`): JSON mapping a model name to USD per MILLION tokens per class, with an
optional "default" entry used for a model that has no entry of its own:
    {"claude-sonnet-5-5": {"input": 3, "output": 15, "cache_read": 0.3, "cache_creation": 3.75,
                           "thought": 15}, "default": {...}}
A class missing from the entry is priced at 0 and reported as a gap, except `thought`, which is simply
not billed separately when absent (it is usually already inside `output_tokens`).

Python 3 stdlib only.
"""

import argparse
import csv
import json
import os
import sqlite3
import statistics
import sys
from datetime import datetime, timezone
from pathlib import Path

TOKEN_CLASSES = ("input", "output", "cache_read", "cache_creation", "thought")
TOKEN_COLUMNS = {
    "input": "input_tokens",
    "output": "output_tokens",
    "cache_read": "cache_read_tokens",
    "cache_creation": "cache_creation_tokens",
    "thought": "thought_tokens",
}
# core/src/tree_job/relaunch.rs:117,122
RESCUE_PREFIX = "rescue-"
RESOLVE_PREFIX = "resolve-"
# Branch.extra counters (flattened into manifest.branches.<name>); core/src/tree_job/*.rs
BRANCH_COUNTERS = ("conflict_attempts", "merge_retries", "autofmt_runs")
# Manifest-level array (manifest.extra), core/src/tree_job/start_log.rs:215
REBASES_KEY = "start_rebases"
RED_STATUSES = ("failed", "errored")  # core/src/verify/runs.rs:43-44


def default_db_path():
    """`<data_local_dir>/nucleos/NucleOS/data/nucleos.db`, or `$NUCLEOS_DATA_DIR/nucleos.db`.

    Mirrors core/src/data_dir.rs (`ProjectDirs::from("dev", "nucleos", "NucleOS")`) on Windows;
    other platforms use their usual per-user data directory.
    """
    override = os.environ.get("NUCLEOS_DATA_DIR")
    if override:
        return Path(override) / "nucleos.db"
    if sys.platform == "win32":
        base = Path(os.environ.get("LOCALAPPDATA", str(Path.home() / "AppData" / "Local")))
        return base / "nucleos" / "NucleOS" / "data" / "nucleos.db"
    if sys.platform == "darwin":
        return Path.home() / "Library" / "Application Support" / "dev.nucleos.NucleOS" / "nucleos.db"
    base = Path(os.environ.get("XDG_DATA_HOME", str(Path.home() / ".local" / "share")))
    return base / "NucleOS" / "nucleos.db"


def parse_ts(text):
    """RFC 3339 text to an aware datetime, or None."""
    if not text:
        return None
    try:
        parsed = datetime.fromisoformat(str(text).replace("Z", "+00:00"))
    except ValueError:
        return None
    if parsed.tzinfo is None:
        parsed = parsed.replace(tzinfo=timezone.utc)
    return parsed


def seconds(start, end):
    if start is None or end is None:
        return None
    return (end - start).total_seconds()


class Db:
    """Read-only connection with schema probes and a gap log."""

    def __init__(self, path):
        uri = "file:" + Path(path).resolve().as_posix() + "?mode=ro"
        self.conn = sqlite3.connect(uri, uri=True)
        self.conn.row_factory = sqlite3.Row
        self.gaps = []

    def gap(self, metric, why):
        self.gaps.append({"metric": metric, "why": why})

    def has_table(self, name):
        row = self.conn.execute(
            "SELECT 1 FROM sqlite_master WHERE name = ? AND type IN ('table', 'view')", (name,)
        ).fetchone()
        return row is not None

    def columns(self, table):
        if not self.has_table(table):
            return set()
        return {r["name"] for r in self.conn.execute(f"PRAGMA table_info({table})")}

    def need(self, metric, table, *cols):
        """True when the table and every column exist; otherwise logs the gap."""
        have = self.columns(table)
        if not have:
            self.gap(metric, f"table {table} is missing")
            return False
        missing = [c for c in cols if c not in have]
        if missing:
            self.gap(metric, f"{table} lacks column(s) {', '.join(missing)}")
            return False
        return True

    def rows(self, sql, params=()):
        return self.conn.execute(sql, params).fetchall()


def marks(n):
    return ",".join("?" * n)


# ---------------------------------------------------------------------------------------------
# Metrics
# ---------------------------------------------------------------------------------------------


def load_trees(db, project_id):
    """tree_jobs of the project: [{id, root_node_id, created_at, state, manifest}]."""
    if not db.need("trees", "tree_jobs", "id", "root_node_id", "project_id", "created_at"):
        return []
    cols = db.columns("tree_jobs")
    sel = "id, root_node_id, created_at" + (", state" if "state" in cols else ", NULL AS state")
    sel += ", manifest" if "manifest" in cols else ", NULL AS manifest"
    trees = [dict(r) for r in db.rows(f"SELECT {sel} FROM tree_jobs WHERE project_id = ?", (project_id,))]
    if not trees:
        db.gap("trees", f"no tree_jobs row for project_id {project_id}")
    return trees


def metric_total_time(db, trees):
    """tree_jobs.created_at -> latest `close` of the root node in tree_journal."""
    out = {"per_tree": [], "total_seconds": None}
    if not trees:
        return out
    journal_ok = db.need("total_time", "tree_journal", "tree_job_id", "node_id", "kind", "at")
    starts, ends = [], []
    for tree in trees:
        start = parse_ts(tree["created_at"])
        end = None
        if journal_ok:
            row = db.rows(
                "SELECT MAX(at) AS at FROM tree_journal WHERE tree_job_id = ? AND kind = 'close' AND node_id = ?",
                (tree["id"], tree["root_node_id"]),
            )
            end = parse_ts(row[0]["at"]) if row else None
            if end is None:
                db.gap("total_time", f"tree {tree['id']} has no close entry for its root node")
        out["per_tree"].append(
            {"tree_id": tree["id"], "created_at": tree["created_at"],
             "closed_at": end.isoformat() if end else None, "seconds": seconds(start, end)}
        )
        if start:
            starts.append(start)
        if end:
            ends.append(end)
    if starts and ends and all(t["seconds"] is not None for t in out["per_tree"]):
        out["total_seconds"] = seconds(min(starts), max(ends))
    return out


def load_nodes(db, trees):
    """work_nodes of the trees joined with their run ids (work_node_runs + work_nodes.run_id)."""
    if not trees:
        return []
    if not db.need("nodes", "work_nodes", "id", "root_id", "kind", "status", "created_at", "closed_at"):
        return []
    cols = db.columns("work_nodes")
    roots = [t["root_node_id"] for t in trees]
    ids = [t["id"] for t in trees]
    where = f"root_id IN ({marks(len(roots))})"
    params = list(roots)
    if "tree_job_id" in cols:
        where += f" OR tree_job_id IN ({marks(len(ids))})"
        params += ids
    extra = ", parent_id" if "parent_id" in cols else ", NULL AS parent_id"
    extra += ", changed_lines" if "changed_lines" in cols else ", NULL AS changed_lines"
    extra += ", run_id" if "run_id" in cols else ", NULL AS run_id"
    nodes = [dict(r) for r in db.rows(
        f"SELECT id, root_id, kind, status, created_at, closed_at{extra} FROM work_nodes WHERE {where}",
        params)]
    run_ids = {n["id"]: set() for n in nodes}
    for n in nodes:
        try:
            if n["run_id"] not in (None, ""):
                run_ids[n["id"]].add(int(n["run_id"]))
        except (TypeError, ValueError):
            pass
    if db.need("node_runs", "work_node_runs", "node_id", "run_id"):
        for r in db.rows("SELECT node_id, run_id FROM work_node_runs"):
            if r["node_id"] in run_ids:
                run_ids[r["node_id"]].add(int(r["run_id"]))
    for n in nodes:
        n["run_ids"] = sorted(run_ids[n["id"]])
    return nodes


def load_runs(db, run_ids):
    """runs by id: {id: {created_at, completed_at, model, tokens..., cost_usd}} (missing columns -> None)."""
    if not run_ids:
        return {}
    if not db.need("runs", "runs", "id", "created_at", "completed_at"):
        return {}
    cols = db.columns("runs")
    optional = ["model", "cost_usd"] + list(TOKEN_COLUMNS.values())
    sel = ", ".join(c if c in cols else f"NULL AS {c}" for c in optional)
    for c in optional:
        if c not in cols:
            db.gap("runs", f"runs.{c} is missing")
    ids = sorted(run_ids)
    out = {}
    for i in range(0, len(ids), 500):
        chunk = ids[i:i + 500]
        for r in db.rows(
            f"SELECT id, created_at, completed_at, {sel} FROM runs WHERE id IN ({marks(len(chunk))})", chunk
        ):
            out[r["id"]] = dict(r)
    return out


def node_interval(node):
    return parse_ts(node["created_at"]), parse_ts(node["closed_at"])


def parallelism(intervals):
    """(max, time-weighted mean) of concurrent intervals over [first start, last end].

    The mean counts idle gaps between leaves as zero, so a serial chain with waiting reads below 1.
    Touching intervals do not overlap.
    """
    events = []
    for start, end in intervals:
        if start is None or end is None or end < start:
            continue
        events.append((start, 1))
        events.append((end, -1))
    if not events:
        return None, None
    events.sort(key=lambda e: (e[0], e[1]))  # ends (-1) before starts at the same instant
    live = peak = 0
    area = 0.0
    prev = events[0][0]
    for at, delta in events:
        area += live * (at - prev).total_seconds()
        prev = at
        live += delta
        peak = max(peak, live)
    span = (events[-1][0] - events[0][0]).total_seconds()
    mean = area / span if span > 0 else None
    return peak, mean


def metric_parallelism(db, nodes):
    leaves = [n for n in nodes if n["kind"] == "leaf"]
    out = {"leaves": len(leaves), "max": None, "mean": None}
    if not leaves:
        db.gap("parallelism", "no leaf nodes")
        return out
    open_leaves = [n for n in leaves if not n["closed_at"]]
    if open_leaves:
        db.gap("parallelism", f"{len(open_leaves)} leaf node(s) have no closed_at and are skipped")
    out["max"], out["mean"] = parallelism([node_interval(n) for n in leaves])
    return out


def metric_dispatch_latency(db, nodes, runs):
    """Gap between a run's end and the next run's start on the same node (a branch's runs)."""
    gaps = []
    per_node = {}
    for n in nodes:
        seq = [runs[r] for r in n["run_ids"] if r in runs]
        seq = [(parse_ts(r["created_at"]), parse_ts(r["completed_at"])) for r in seq]
        seq = sorted((s, e) for s, e in seq if s is not None)
        node_gaps = []
        for (_, prev_end), (next_start, _) in zip(seq, seq[1:]):
            if prev_end is None:
                continue
            gap = seconds(prev_end, next_start)
            if gap is not None and gap >= 0:
                node_gaps.append(gap)
        per_node[n["id"]] = node_gaps
        gaps += node_gaps
    out = {"count": len(gaps), "median": None, "mean": None, "max": None}
    if not gaps:
        db.gap("dispatch_latency", "no node has two runs with timestamps, so there is no gap to measure")
        return out, per_node
    out.update(median=statistics.median(gaps), mean=statistics.fmean(gaps), max=max(gaps))
    return out, per_node


def price_for(table, model):
    if not table:
        return None
    return table.get(model) or table.get("default")


def metric_tokens(db, runs, price_table):
    totals = {c: None for c in TOKEN_CLASSES}
    per_model = {}
    cost_ledger = None
    for r in runs.values():
        model = r.get("model") or "unknown"
        bucket = per_model.setdefault(model, {c: 0 for c in TOKEN_CLASSES})
        for cls in TOKEN_CLASSES:
            value = r.get(TOKEN_COLUMNS[cls])
            if value is not None:
                bucket[cls] += value
                totals[cls] = (totals[cls] or 0) + value
        if r.get("cost_usd") is not None:
            cost_ledger = (cost_ledger or 0.0) + r["cost_usd"]
    unmeasured = sum(1 for r in runs.values() if r.get("input_tokens") is None)
    if unmeasured:
        db.gap("tokens", f"{unmeasured} run(s) reported no token counts (NULL, not zero)")
    cost = None
    if price_table is None:
        db.gap("cost", "no --price-table given; cost not computed")
    elif runs:
        cost = 0.0
        for model, bucket in per_model.items():
            price = price_for(price_table, model)
            if price is None:
                db.gap("cost", f"no price for model {model} and no default entry")
                cost = None
                break
            for cls, tokens in bucket.items():
                if cls not in price:
                    if cls != "thought" and tokens:
                        db.gap("cost", f"price for {model} has no {cls} class (priced at 0)")
                    continue
                cost += tokens * price[cls] / 1_000_000
    return {"tokens": totals, "runs": len(runs), "cost_usd_table": cost, "cost_usd_ledger_crosscheck": cost_ledger}


def metric_gates(db, project_id):
    out = {"count": None, "total_duration_ms": None, "by_status": None, "by_scope": None,
           "by_group": None, "by_origin": None, "red": None}
    if not db.need("gates", "verify_runs", "project_id", "status", "scope", "duration_ms"):
        return out
    cols = db.columns("verify_runs")
    group = "group_name" if "group_name" in cols else "NULL"
    origin = "origin" if "origin" in cols else "NULL"
    if group == "NULL":
        db.gap("gates", "verify_runs.group_name is missing")
    rows = db.rows(
        f"SELECT status, scope, {group} AS grp, {origin} AS origin, duration_ms FROM verify_runs WHERE project_id = ?",
        (project_id,))
    out["count"] = len(rows)
    out["total_duration_ms"] = sum(r["duration_ms"] or 0 for r in rows)
    for key, col in (("by_status", "status"), ("by_scope", "scope"), ("by_group", "grp"), ("by_origin", "origin")):
        counts = {}
        for r in rows:
            counts[str(r[col])] = counts.get(str(r[col]), 0) + 1
        out[key] = counts
    out["red"] = sum(1 for r in rows if r["status"] in RED_STATUSES)
    if not rows:
        db.gap("gates", f"no verify_runs row for project_id {project_id}")
    return out


def metric_verification_fraction(db, gates, nodes):
    """Sum of gate durations over the sum of leaf durations (leaf-hours); no critical path."""
    if gates["total_duration_ms"] is None:
        db.gap("verification_fraction", "gate durations unavailable")
        return None
    total = 0.0
    for n in nodes:
        if n["kind"] != "leaf":
            continue
        d = seconds(*node_interval(n))
        if d is not None and d >= 0:
            total += d
    if total <= 0:
        db.gap("verification_fraction", "no leaf duration to divide by")
        return None
    return (gates["total_duration_ms"] / 1000.0) / total


def metric_rescues(db, project_id, nodes):
    out = {"rescue": None, "resolve": None}
    if not db.need("rescues", "tree_launches", "node_id", "key"):
        return out
    cols = db.columns("tree_launches")
    node_ids = [n["id"] for n in nodes]
    clauses, params = [], []
    if "project_id" in cols:
        clauses.append("project_id = ?")
        params.append(project_id)
    if node_ids:
        clauses.append(f"node_id IN ({marks(len(node_ids))})")
        params += node_ids
    if not clauses:
        db.gap("rescues", "tree_launches has no project_id and the project has no nodes")
        return out
    keys = [r["key"] for r in db.rows(
        f"SELECT key FROM tree_launches WHERE {' OR '.join(clauses)}", params)]
    out["rescue"] = sum(1 for k in keys if k.startswith(RESCUE_PREFIX))
    out["resolve"] = sum(1 for k in keys if k.startswith(RESOLVE_PREFIX))
    return out


def metric_conflicts(db, project_id, trees):
    out = {"vcs_requests": None, "vcs_attempts": None, "vcs_resolution_attempts": None,
           "conflict_attempts": None, "merge_retries": None, "autofmt_runs": None, "start_rebases": None}
    if db.need("conflicts", "vcs_requests", "project_id", "attempts"):
        has_res = "resolution_attempts" in db.columns("vcs_requests")
        if not has_res:
            db.gap("conflicts", "vcs_requests.resolution_attempts is missing")
        r = db.rows(
            f"SELECT COUNT(*) AS n, COALESCE(SUM(attempts), 0) AS a, "
            f"{'COALESCE(SUM(resolution_attempts), 0)' if has_res else 'NULL'} AS ra "
            f"FROM vcs_requests WHERE project_id = ?", (project_id,))[0]
        out.update(vcs_requests=r["n"], vcs_attempts=r["a"], vcs_resolution_attempts=r["ra"])
    manifests = [t["manifest"] for t in trees]
    if not trees or any(m is None for m in manifests):
        db.gap("manifest_counters", "tree_jobs.manifest unavailable")
        return out
    sums = {k: 0 for k in BRANCH_COUNTERS}
    rebases = 0
    for raw in manifests:
        try:
            manifest = json.loads(raw)
        except (TypeError, ValueError):
            db.gap("manifest_counters", "a tree_jobs.manifest is not valid JSON")
            return out
        for branch in (manifest.get("branches") or {}).values():
            for key in BRANCH_COUNTERS:
                value = branch.get(key)
                if isinstance(value, (int, float)):
                    sums[key] += int(value)
        log = manifest.get(REBASES_KEY)
        if isinstance(log, list):
            rebases += len(log)
    out.update(sums)
    out["start_rebases"] = rebases
    return out


def metric_decisions(db, trees):
    """decisions.tree_id is tree_jobs.id (core/migrations/0263:4, core/src/tree_job/auto_default.rs:204)."""
    out = {"count": None, "by_status": None, "by_origin": None}
    if not trees:
        return out
    if not db.need("decisions", "decisions", "tree_id", "status"):
        return out
    cols = db.columns("decisions")
    origin = "origin" if "origin" in cols else "NULL"
    ids = [t["id"] for t in trees]
    rows = db.rows(
        f"SELECT status, {origin} AS origin FROM decisions WHERE tree_id IN ({marks(len(ids))})", ids)
    out["count"] = len(rows)
    for key, col in (("by_status", "status"), ("by_origin", "origin")):
        counts = {}
        for r in rows:
            counts[str(r[col])] = counts.get(str(r[col]), 0) + 1
        out[key] = counts
    return out


# ---------------------------------------------------------------------------------------------
# Report
# ---------------------------------------------------------------------------------------------


def build_report(db, project_id, label, price_table):
    trees = load_trees(db, project_id)
    nodes = load_nodes(db, trees)
    run_ids = {r for n in nodes for r in n["run_ids"]}
    if nodes and not run_ids:
        db.gap("runs", "no run is linked to the project's nodes")
    runs = load_runs(db, run_ids)
    total = metric_total_time(db, trees)
    par = metric_parallelism(db, nodes)
    latency, latency_per_node = metric_dispatch_latency(db, nodes, runs)
    tokens = metric_tokens(db, runs, price_table)
    gates = metric_gates(db, project_id)
    fraction = metric_verification_fraction(db, gates, nodes)
    rescues = metric_rescues(db, project_id, nodes)
    conflicts = metric_conflicts(db, project_id, trees)
    decisions = metric_decisions(db, trees)
    leaf_seconds = sum(
        s for s in (seconds(*node_interval(n)) for n in nodes if n["kind"] == "leaf") if s is not None)
    rework = None
    if gates["red"] is not None and rescues["rescue"] is not None:
        rework = gates["red"] + rescues["rescue"]
    node_rows = []
    for n in nodes:
        start, end = node_interval(n)
        node_runs = [runs[r] for r in n["run_ids"] if r in runs]
        lat = latency_per_node.get(n["id"]) or []
        node_rows.append({
            "node_id": n["id"], "parent_id": n["parent_id"], "kind": n["kind"], "status": n["status"],
            "created_at": n["created_at"], "closed_at": n["closed_at"], "seconds": seconds(start, end),
            "runs": len(node_runs), "changed_lines": n["changed_lines"],
            "input_tokens": sum_or_none(node_runs, "input_tokens"),
            "output_tokens": sum_or_none(node_runs, "output_tokens"),
            "cache_read_tokens": sum_or_none(node_runs, "cache_read_tokens"),
            "cache_creation_tokens": sum_or_none(node_runs, "cache_creation_tokens"),
            "dispatch_latency_mean": statistics.fmean(lat) if lat else None,
        })
    return {
        "label": label, "project_id": project_id,
        "collected_at": datetime.now(timezone.utc).isoformat(),
        "trees": [t["id"] for t in trees],
        "total_time": total,
        "nodes": {"count": len(nodes), "leaves": par["leaves"],
                  "by_kind": count_by(nodes, "kind"), "by_status": count_by(nodes, "status"),
                  "leaf_seconds": leaf_seconds},
        "parallelism": par,
        "dispatch_latency_seconds": latency,
        "tokens": tokens,
        "gates": gates,
        "verification_fraction": fraction,
        "launches": rescues,
        "conflicts": conflicts,
        "owner_decisions": decisions,
        "rework": rework,
        "gaps": db.gaps,
        "node_rows": node_rows,
    }


def sum_or_none(rows, col):
    vals = [r[col] for r in rows if r.get(col) is not None]
    return sum(vals) if vals else None


def count_by(items, key):
    out = {}
    for item in items:
        out[str(item[key])] = out.get(str(item[key]), 0) + 1
    return out


RUN_COLUMNS = [
    "label", "project_id", "collected_at", "trees", "total_seconds", "nodes", "leaves", "leaf_seconds",
    "parallelism_max", "parallelism_mean", "dispatch_latency_median_s", "input_tokens", "output_tokens",
    "cache_read_tokens", "cache_creation_tokens", "thought_tokens", "cost_usd_table", "cost_usd_ledger",
    "gates", "gates_red", "gate_seconds", "verification_fraction", "rescues", "resolves", "vcs_requests",
    "vcs_attempts", "vcs_resolution_attempts", "conflict_attempts", "merge_retries", "start_rebases",
    "autofmt_runs", "owner_decisions", "rework", "gaps",
]
NODE_COLUMNS = ["label"] + list(
    ["node_id", "parent_id", "kind", "status", "created_at", "closed_at", "seconds", "runs", "changed_lines",
     "input_tokens", "output_tokens", "cache_read_tokens", "cache_creation_tokens", "dispatch_latency_mean"])


def run_row(rep):
    tok = rep["tokens"]["tokens"]
    gate_ms = rep["gates"]["total_duration_ms"]
    return {
        "label": rep["label"], "project_id": rep["project_id"], "collected_at": rep["collected_at"],
        "trees": len(rep["trees"]), "total_seconds": rep["total_time"]["total_seconds"],
        "nodes": rep["nodes"]["count"], "leaves": rep["nodes"]["leaves"],
        "leaf_seconds": rep["nodes"]["leaf_seconds"],
        "parallelism_max": rep["parallelism"]["max"], "parallelism_mean": rep["parallelism"]["mean"],
        "dispatch_latency_median_s": rep["dispatch_latency_seconds"]["median"],
        "input_tokens": tok["input"], "output_tokens": tok["output"],
        "cache_read_tokens": tok["cache_read"], "cache_creation_tokens": tok["cache_creation"],
        "thought_tokens": tok["thought"], "cost_usd_table": rep["tokens"]["cost_usd_table"],
        "cost_usd_ledger": rep["tokens"]["cost_usd_ledger_crosscheck"],
        "gates": rep["gates"]["count"], "gates_red": rep["gates"]["red"],
        "gate_seconds": gate_ms / 1000.0 if gate_ms is not None else None,
        "verification_fraction": rep["verification_fraction"],
        "rescues": rep["launches"]["rescue"], "resolves": rep["launches"]["resolve"],
        "vcs_requests": rep["conflicts"]["vcs_requests"], "vcs_attempts": rep["conflicts"]["vcs_attempts"],
        "vcs_resolution_attempts": rep["conflicts"]["vcs_resolution_attempts"],
        "conflict_attempts": rep["conflicts"]["conflict_attempts"],
        "merge_retries": rep["conflicts"]["merge_retries"], "start_rebases": rep["conflicts"]["start_rebases"],
        "autofmt_runs": rep["conflicts"]["autofmt_runs"], "owner_decisions": rep["owner_decisions"]["count"],
        "rework": rep["rework"], "gaps": "; ".join(f"{g['metric']}: {g['why']}" for g in rep["gaps"]),
    }


def append_csv(path, columns, rows):
    path = Path(path)
    fresh = not path.exists() or path.stat().st_size == 0
    with open(path, "a", newline="", encoding="utf-8") as fh:
        writer = csv.DictWriter(fh, fieldnames=columns, extrasaction="ignore")
        if fresh:
            writer.writeheader()
        for row in rows:
            writer.writerow({k: ("" if v is None else v) for k, v in row.items()})


def write_outputs(rep, out_dir):
    out = Path(out_dir)
    out.mkdir(parents=True, exist_ok=True)
    (out / f"{rep['label']}.json").write_text(json.dumps(rep, indent=2, ensure_ascii=False), encoding="utf-8")
    append_csv(out / "runs.csv", RUN_COLUMNS, [run_row(rep)])
    append_csv(out / "nodes.csv", NODE_COLUMNS, [dict(n, label=rep["label"]) for n in rep["node_rows"]])


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--db", default=str(default_db_path()), help="path to nucleos.db (default: the daemon's)")
    ap.add_argument("--project-id", required=True)
    ap.add_argument("--run-id", help="label of the run (default: the project id)")
    ap.add_argument("--price-table", help="JSON file, USD per million tokens per model and class")
    ap.add_argument("--out", required=True, help="output directory")
    args = ap.parse_args(argv)
    if not Path(args.db).exists():
        print(f"bench_report: database not found: {args.db}", file=sys.stderr)
        return 2
    price_table = None
    if args.price_table:
        price_table = json.loads(Path(args.price_table).read_text(encoding="utf-8"))
    db = Db(args.db)
    try:
        rep = build_report(db, args.project_id, args.run_id or args.project_id, price_table)
    finally:
        db.conn.close()
    write_outputs(rep, args.out)
    print(f"bench_report: wrote {Path(args.out) / (rep['label'] + '.json')} ({len(rep['gaps'])} gap(s))")
    return 0


if __name__ == "__main__":
    sys.exit(main())
