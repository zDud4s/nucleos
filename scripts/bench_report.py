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
from datetime import datetime, timedelta, timezone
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
    sel += ", updated_at" if "updated_at" in cols else ", NULL AS updated_at"
    sel += ", manifest" if "manifest" in cols else ", NULL AS manifest"
    trees = [dict(r) for r in db.rows(f"SELECT {sel} FROM tree_jobs WHERE project_id = ?", (project_id,))]
    if not trees:
        db.gap("trees", f"no tree_jobs row for project_id {project_id}")
    return trees


TERMINAL_TREE_STATES = ("finished", "failed", "abandoned", "closed", "done")
# Journal kinds that end a node's own work (its agent closed, or its run ended); a merge, a park or a
# decision that comes after is the owner's or the daemon's time, not the node's.
WORK_END_KINDS = ("close", "run_closed")
VCS_FAILED = ("failed", "blocked", "rejected", "cancelled", "interrupted")
IDENTITY_MARKERS = ("author identity unknown", "please tell me who you are", "unable to auto-detect email",
                    "empty ident name", "user.email")


def union(intervals):
    """Merged, sorted [(start, end)] of the intervals with both ends; touching ones merge."""
    spans = sorted((s, e) for s, e in intervals if s is not None and e is not None and e >= s)
    merged = []
    for s, e in spans:
        if merged and s <= merged[-1][1]:
            merged[-1] = (merged[-1][0], max(merged[-1][1], e))
        else:
            merged.append((s, e))
    return merged


def length(merged):
    return sum((e - s).total_seconds() for s, e in merged)


def overlap(a, b):
    """Seconds shared by two merged interval lists."""
    total = 0.0
    for s1, e1 in a:
        for s2, e2 in b:
            lo, hi = max(s1, s2), min(e1, e2)
            if hi > lo:
                total += (hi - lo).total_seconds()
    return total


def load_journal(db, trees):
    """tree_journal rows of the trees: [{tree_job_id, node_id, kind, at, payload}]."""
    if not trees or not db.need("journal", "tree_journal", "tree_job_id", "node_id", "kind", "at"):
        return []
    payload = "payload" if "payload" in db.columns("tree_journal") else "NULL AS payload"
    ids = [t["id"] for t in trees]
    return [dict(r) for r in db.rows(
        f"SELECT tree_job_id, node_id, kind, at, {payload} FROM tree_journal "
        f"WHERE tree_job_id IN ({marks(len(ids))})", ids)]


def merge_end_of(db, project_id):
    """Latest finish of a succeeded VCS merge of the project (the landing), or None."""
    if not db.need("landing", "vcs_requests", "project_id", "op", "status", "finished_at"):
        return None
    row = db.rows("SELECT MAX(finished_at) AS at FROM vcs_requests "
                  "WHERE project_id = ? AND op = 'merge' AND status = 'succeeded'", (project_id,))
    return parse_ts(row[0]["at"]) if row else None


def tree_end(tree, nodes, journal):
    """(end, source): the last of the tree's node closes, journal events and (when terminal) its row.

    `tree_jobs.updated_at` and a root `close` entry both come early or late of the real finish: the
    root's `close` is the planner's, the node's closed_at is the landing's, so no single one is used.
    """
    cands = []
    for n in nodes:
        if n["root_id"] == tree["root_node_id"] and parse_ts(n["closed_at"]):
            cands.append((parse_ts(n["closed_at"]), "node_closed_at"))
    for j in journal:
        if j["tree_job_id"] == tree["id"] and parse_ts(j["at"]):
            cands.append((parse_ts(j["at"]), "journal_" + str(j["kind"])))
    if tree.get("state") in TERMINAL_TREE_STATES and parse_ts(tree.get("updated_at")):
        cands.append((parse_ts(tree["updated_at"]), "tree_updated_at"))
    return max(cands, key=lambda c: c[0]) if cands else (None, None)


def decision_id_of(entry):
    try:
        return (json.loads(entry["payload"]) or {}).get("decision_id")
    except (TypeError, ValueError, AttributeError):
        return None


def load_owner_waits(db, trees, journal, ends):
    """Intervals an owner decision stood open: [{decision_id, tree_id, node_id, status, start, end}].

    Start is the journal's `decision_asked` (a decision row's `at` is rewritten when it is answered).
    End is the answer; an unanswered decision the daemon closed and re-asked (`orphan_decision`) keeps
    waiting until the next decision of the tree; one still open waits until the tree's end.
    """
    if not trees or not db.need("owner_wait", "decisions", "id", "tree_id", "status", "at"):
        return []
    cols = db.columns("decisions")
    opt = ", ".join(c if c in cols else f"NULL AS {c}" for c in ("node_id", "answered_at", "closed_at"))
    ids = [t["id"] for t in trees]
    rows = [dict(r) for r in db.rows(
        f"SELECT id, tree_id, status, at, {opt} FROM decisions WHERE tree_id IN ({marks(len(ids))})", ids)]
    asked, answered = {}, {}
    for j in journal:
        did = decision_id_of(j)
        if did is None:
            continue
        if j["kind"] == "decision_asked":
            asked[did] = min(asked.get(did, j["at"]), j["at"])
        elif j["kind"] == "decision_answered":
            answered[did] = max(answered.get(did, j["at"]), j["at"])
    for r in rows:
        r["start"] = parse_ts(asked.get(r["id"]) or r["at"])
    out = []
    for r in rows:
        if r["start"] is None:
            continue
        end = parse_ts(answered.get(r["id"]) or r["answered_at"])
        if end is None:
            later = sorted(o["start"] for o in rows
                           if o["tree_id"] == r["tree_id"] and o["start"] and o["start"] > r["start"])
            if r["status"] == "open":
                end = ends.get(r["tree_id"])
            elif later:
                end = later[0]
            else:
                end = parse_ts(r["closed_at"]) or ends.get(r["tree_id"])
        if end is None or end < r["start"]:
            continue
        out.append({"decision_id": r["id"], "tree_id": r["tree_id"], "node_id": r["node_id"],
                    "status": r["status"], "start": r["start"], "end": end})
    return out


def metric_total_time(db, project_id, trees, nodes, journal, merge_end, waits):
    """Tree creation to the last node close / journal event / landing / tree close, plus owner wait.

    `total_seconds` is the length of the union of the trees' intervals (an auto-fix tree that runs
    beside the main one is not added twice); `owner_wait.seconds` is the union of the decision waits
    inside it, and `compute_seconds` the rest.
    """
    out = {"per_tree": [], "total_seconds": None, "span_seconds": None, "compute_seconds": None,
           "extra_trees": [], "owner_wait": {"seconds": None, "decisions": 0, "intervals": []}}
    if not trees:
        return out
    main = next((t for t in trees if t["id"] == project_id), trees[0])
    spans, ends = [], {}
    for tree in trees:
        start = parse_ts(tree["created_at"])
        end, source = tree_end(tree, nodes, journal)
        if tree is main and merge_end and (end is None or merge_end > end):
            end, source = merge_end, "vcs_merge"
        if end is None:
            db.gap("total_time", f"tree {tree['id']} has no node close, journal entry or terminal state")
        ends[tree["id"]] = end
        row = {"tree_id": tree["id"], "created_at": tree["created_at"],
               "closed_at": end.isoformat() if end else None, "end_source": source,
               "seconds": seconds(start, end), "extra": tree is not main}
        out["per_tree"].append(row)
        if row["extra"]:
            out["extra_trees"].append({"tree_id": tree["id"], "seconds": row["seconds"]})
        spans.append((start, end))
    merged = union(spans)
    if merged and all(t["seconds"] is not None for t in out["per_tree"]):
        out["total_seconds"] = length(merged)
        out["span_seconds"] = seconds(merged[0][0], merged[-1][1])
    wait_merged = union((w["start"], w["end"]) for w in waits)
    wait = overlap(wait_merged, merged)
    out["owner_wait"] = {
        "seconds": wait, "decisions": len(waits),
        "intervals": [{"decision_id": w["decision_id"], "status": w["status"], "start": w["start"].isoformat(),
                       "end": w["end"].isoformat(), "seconds": seconds(w["start"], w["end"])} for w in waits]}
    if out["total_seconds"] is not None:
        out["compute_seconds"] = out["total_seconds"] - wait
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


def node_window(node, runs, journal_by_node):
    """(start, end, source) of a node's own work.

    The node's `closed_at` is the landing: it follows a merge that can wait hours on an owner
    decision, so it is only the last resort. The end is the later of the node's last journal
    `close` / `run_closed` and its last run's `completed_at`.
    """
    start = parse_ts(node["created_at"])
    entries = journal_by_node.get(node["id"], [])
    ends = [parse_ts(j["at"]) for j in entries if j["kind"] in WORK_END_KINDS]
    ends += [parse_ts(runs[r]["completed_at"]) for r in node["run_ids"] if r in runs]
    ends = [e for e in ends if e]
    if ends:
        return start, max(ends), "work_end"
    if parse_ts(node["closed_at"]):
        return start, parse_ts(node["closed_at"]), "closed_at"
    last = [parse_ts(j["at"]) for j in entries if parse_ts(j["at"])]
    if last:
        return start, max(last), "last_journal_event"
    return start, None, "none"


def apply_windows(db, nodes, runs, journal, waits):
    """Sets win_start / win_end / win_source / active_seconds on every node, flags the fallbacks."""
    by_node = {}
    for j in journal:
        by_node.setdefault(j["node_id"], []).append(j)
    wait_by_node = {}
    for w in waits:
        wait_by_node.setdefault(w["node_id"], []).append((w["start"], w["end"]))
    fallback = []
    for n in nodes:
        n["win_start"], n["win_end"], n["win_source"] = node_window(n, runs, by_node)
        raw = seconds(n["win_start"], n["win_end"])
        if raw is not None and raw < 0:
            n["win_end"], raw = None, None
        n["window_seconds"] = raw
        n["active_seconds"] = raw
        if raw is not None and n["id"] in wait_by_node:
            n["active_seconds"] = raw - overlap(union(wait_by_node[n["id"]]), [(n["win_start"], n["win_end"])])
        if n["win_source"] != "work_end" and n["kind"] == "leaf":
            fallback.append(f"{n['id'][:8]} ({n['status']}, {n['win_source']})")
    if fallback:
        db.gap("leaf_seconds", "no close/run_closed entry or run end, window taken from a fallback for "
               + ", ".join(fallback))


def node_interval(node):
    return node["win_start"], node["win_end"]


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
    unmeasured = [n for n in leaves if n["win_end"] is None]
    if unmeasured:
        db.gap("parallelism", f"{len(unmeasured)} leaf node(s) have no end of work at all and are skipped")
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
    """One verify_runs row is one test GROUP of a gate execution; a gate run is (origin, origin_id).

    `count` / `red` / `by_gate_status` count gate runs; `group_runs` / `by_status` ... count rows.
    A row with no origin_id is its own gate run.
    """
    out = {"count": None, "group_runs": None, "total_duration_ms": None, "wall_ms": None,
           "by_status": None, "by_gate_status": None, "by_scope": None, "by_group": None,
           "by_origin": None, "red": None, "red_group_runs": None}
    if not db.need("gates", "verify_runs", "project_id", "status", "scope", "duration_ms"):
        return out
    cols = db.columns("verify_runs")
    group = "group_name" if "group_name" in cols else "NULL"
    origin = "origin" if "origin" in cols else "NULL"
    opt = ", ".join(c if c in cols else f"NULL AS {c}" for c in ("origin_id", "started_at", "finished_at"))
    if group == "NULL":
        db.gap("gates", "verify_runs.group_name is missing")
    if "origin_id" not in cols:
        db.gap("gates", "verify_runs.origin_id is missing: every group row counted as its own gate run")
    rows = db.rows(
        f"SELECT rowid AS rid, status, scope, {group} AS grp, {origin} AS origin, duration_ms, {opt} "
        f"FROM verify_runs WHERE project_id = ?", (project_id,))
    gate_runs = {}
    for r in rows:
        key = (r["origin"], r["origin_id"]) if r["origin_id"] is not None else ("row", r["rid"])
        gate_runs.setdefault(key, []).append(r["status"])
    out["group_runs"] = len(rows)
    out["count"] = len(gate_runs)
    out["total_duration_ms"] = sum(r["duration_ms"] or 0 for r in rows)
    spans = [(parse_ts(r["started_at"]), parse_ts(r["finished_at"])) for r in rows]
    if any(s is not None and e is not None for s, e in spans):
        out["wall_ms"] = length(union(spans)) * 1000.0
    for key, col in (("by_status", "status"), ("by_scope", "scope"), ("by_group", "grp"), ("by_origin", "origin")):
        counts = {}
        for r in rows:
            counts[str(r[col])] = counts.get(str(r[col]), 0) + 1
        out[key] = counts
    by_gate = {}
    for statuses in gate_runs.values():
        red = [x for x in statuses if x in RED_STATUSES]
        verdict = red[0] if red else ("passed" if "passed" in statuses else statuses[0])
        by_gate[verdict] = by_gate.get(verdict, 0) + 1
    out["by_gate_status"] = by_gate
    out["red"] = sum(1 for st in gate_runs.values() if any(x in RED_STATUSES for x in st))
    out["red_group_runs"] = sum(1 for r in rows if r["status"] in RED_STATUSES)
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
        d = n.get("active_seconds")
        if d is not None and d >= 0:
            total += d
    if total <= 0:
        db.gap("verification_fraction", "no leaf duration to divide by")
        return None
    return (gates["total_duration_ms"] / 1000.0) / total


def metric_rescues(db, project_id, nodes, runs):
    """Rescue runs = `tree_launches` rows keyed `rescue-<dead run id>`: the ledger the driver writes
    right before it starts the run (core/src/tree_job/rescue.rs `attempt_up_to`). The journal has no
    rescue entry (only the text of a decision may mention one), so it is no count. Each launch is
    cross-checked against a run opened on the same node within 60 s of it.
    """
    out = {"rescue": None, "resolve": None, "rescue_confirmed_by_run": None, "source": "tree_launches"}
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
    at = "created_at" if "created_at" in cols else "NULL AS created_at"
    launches = db.rows(f"SELECT node_id, key, {at} FROM tree_launches WHERE {' OR '.join(clauses)}", params)
    out["rescue"] = sum(1 for r in launches if r["key"].startswith(RESCUE_PREFIX))
    out["resolve"] = sum(1 for r in launches if r["key"].startswith(RESOLVE_PREFIX))
    starts = {n["id"]: [parse_ts(runs[r]["created_at"]) for r in n["run_ids"] if r in runs] for n in nodes}
    rescues = [r for r in launches if r["key"].startswith(RESCUE_PREFIX)]
    if rescues and all(parse_ts(r["created_at"]) for r in rescues):
        confirmed = 0
        for r in rescues:
            when = parse_ts(r["created_at"])
            if any(s and 0 <= (s - when).total_seconds() <= 60 for s in starts.get(r["node_id"], [])):
                confirmed += 1
        out["rescue_confirmed_by_run"] = confirmed
    return out


def vcs_reason(row):
    """A short reason for a failed or refused VCS request: the identity case is named, else the
    recorded failure_reason, else the last line of the output tail."""
    reason = (row["failure_reason"] or "").strip()
    haystack = f"{reason}\n{row['output_tail'] or ''}".lower()
    if any(m in haystack for m in IDENTITY_MARKERS):
        return "git identity not configured (author/committer unknown)"
    if reason:
        return reason[:120]
    tail = [ln.strip() for ln in (row["output_tail"] or "").splitlines() if ln.strip()]
    return tail[-1][:120] if tail else "no reason recorded"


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
        out.update(vcs_failed_by_reason=None, vcs_failed=None, vcs_by_status=None)
        if db.need("vcs_failures", "vcs_requests", "status"):
            vcols = db.columns("vcs_requests")
            opt = ", ".join(c if c in vcols else f"NULL AS {c}" for c in ("op", "failure_reason", "output_tail"))
            reasons, by_status, failed = {}, {}, 0
            for v in db.rows(f"SELECT status, {opt} FROM vcs_requests WHERE project_id = ?", (project_id,)):
                by_status[v["status"]] = by_status.get(v["status"], 0) + 1
                if v["status"] in VCS_FAILED:
                    failed += 1
                    key = f"{v['op']} {v['status']}: {vcs_reason(v)}"
                    reasons[key] = reasons.get(key, 0) + 1
            out.update(vcs_failed=failed, vcs_failed_by_reason=reasons, vcs_by_status=by_status)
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
# Normalized time (machine-speed probe)
# ---------------------------------------------------------------------------------------------

# A gate row is normalized with the probe sample nearest in time; a sample farther than this from the
# row is no evidence of the machine's speed at that moment, so the row counts as unmeasured.
PROBE_MAX_GAP_S = 1800
# The probe's speed column, first present wins (the probe's current CSV carries the median of its runs;
# the first draft carried the elapsed sum). Bigger = slower machine.
PROBE_VALUE_COLUMNS = ("probe_median_s", "probe_elapsed_sum_s")


def load_probe(path):
    """(samples, why): `samples` is a time-sorted [(datetime, probe_elapsed_sum_s)], `why` says what is
    wrong when it is empty. Rows with a non-zero exit code, no timestamp or no number are skipped.

    Columns are found by name (`iso_utc`, `probe_median_s` or `probe_elapsed_sum_s`, any column with "exit" in its name),
    so extra columns in the probe CSV do not matter.
    """
    if not path:
        return [], "no --probe file given"
    p = Path(path)
    if not p.exists():
        return [], f"probe file not found: {p}"
    samples = []
    try:
        with open(p, newline="", encoding="utf-8") as fh:
            reader = csv.DictReader(fh)
            fields = reader.fieldnames or []
            value_col = next((c for c in PROBE_VALUE_COLUMNS if c in fields), None)
            if value_col is None:
                return [], "probe file has none of the columns " + ", ".join(PROBE_VALUE_COLUMNS)
            ts_col = "iso_utc" if "iso_utc" in fields else fields[0]
            exit_cols = [c for c in fields if "exit" in c.lower()]
            for row in reader:
                at = parse_ts(row.get(ts_col))
                try:
                    value = float(row.get(value_col))
                except (TypeError, ValueError):
                    continue
                if at is None or value <= 0:
                    continue
                if any((row.get(c) or "0").strip() not in ("0", "") for c in exit_cols):
                    continue
                samples.append((at, value))
    except (OSError, csv.Error, UnicodeDecodeError) as exc:
        return [], f"probe file unreadable: {exc}"
    samples.sort(key=lambda x: x[0])
    return samples, (None if samples else "probe file has no usable sample")


def nearest_sample(samples, at):
    """(value, distance_seconds) of the sample nearest `at`, or (None, None) when there is none or it
    is farther than PROBE_MAX_GAP_S."""
    if not samples or at is None:
        return None, None
    at_s, value = min(samples, key=lambda s: abs((s[0] - at).total_seconds()))
    dist = abs((at_s - at).total_seconds())
    return (value, dist) if dist <= PROBE_MAX_GAP_S else (None, None)


def epoch_ms(ms):
    try:
        ms = float(ms)
    except (TypeError, ValueError):
        return None
    return datetime.fromtimestamp(ms / 1000.0, timezone.utc) if ms > 1e11 else None


def gate_time_rows(db, project_id):
    """Per verify_runs row: {exec: (start, end), dur_s, queue: (enqueued, start) | None, at}."""
    if not db.need("time_split", "verify_runs", "project_id", "duration_ms", "started_at"):
        return None
    cols = db.columns("verify_runs")
    opt = ", ".join(c if c in cols else f"NULL AS {c}" for c in ("finished_at", "enqueued_ms"))
    out = []
    for r in db.rows(f"SELECT duration_ms, started_at, {opt} FROM verify_runs "
                     f"WHERE project_id = ? AND started_at IS NOT NULL", (project_id,)):
        start = parse_ts(r["started_at"])
        if start is None:
            continue
        dur = (r["duration_ms"] or 0) / 1000.0
        end = parse_ts(r["finished_at"]) or (start + timedelta(seconds=dur))
        enq = epoch_ms(r["enqueued_ms"])
        out.append({"exec": (start, end), "dur_s": dur, "at": start + (end - start) / 2,
                    "queue": (enq, start) if enq is not None and enq <= start else None})
    if "enqueued_ms" not in cols:
        db.gap("gate_queue_wait", "verify_runs.enqueued_ms is missing")
    return out


def metric_time_split(db, project_id, total, nodes, runs, gates, rework, rescues, conflicts, probe, probe_ref):
    """Wall time split into what is machine-bound, what is not, and what is not NucleOS work.

    - `gate_exec_seconds`: union of the gate rows' [started_at, finished_at] inside the trees (wall, so
      parallel groups count once). Machine-bound: this is what the probe normalizes.
    - `gate_queue_wait_seconds`: union of [enqueued_ms, started_at] of the same rows (the verify queue's
      admission wait); excluded from the normalized figure, reported separately.
    - `owner_wait_seconds`: as in total_time.
    - `agent_seconds`: leaf active seconds minus the gate execution and gate queue wait that overlap
      each leaf's window (LLM/API-bound). Approximation: a gate of another leaf that runs while this
      one thinks is subtracted too, since verify_runs has no node id.
    - normalization factor of a gate row = probe_ref / probe value of the sample nearest its midpoint
      (a slower machine reads a bigger probe, so the factor shrinks its seconds); the factor of the run
      is the duration-weighted mean over its rows. Any row with no sample within PROBE_MAX_GAP_S makes
      the normalized figures null and is counted.
    - `normalized_compute_s = compute_s - gate_exec_s + gate_exec_s * factor`; the same for leaf seconds
      (`normalized_leaf_seconds = agent_seconds + gate_exec_in_leaves * factor`). The `_excl_queue`
      variants also drop the gate queue wait.
    """
    samples, why = probe
    out = {"gate_exec_seconds": None, "gate_exec_sum_seconds": None, "gate_queue_wait_seconds": None,
           "owner_wait_seconds": total["owner_wait"]["seconds"], "agent_seconds": None,
           "gate_exec_in_leaves_seconds": None, "gate_queue_wait_in_leaves_seconds": None,
           "node_to_first_run_seconds": None,
           "probe": {"samples": len(samples), "ref_seconds": None, "ref_source": None,
                     "rows_normalized": 0, "rows_unmeasured": None, "factor": None, "max_distance_s": None},
           "normalization_factor": None, "normalized_gate_exec_seconds": None,
           "normalized_compute_seconds": None, "normalized_compute_excl_queue_seconds": None,
           "normalized_leaf_seconds": None, "normalized_leaf_excl_queue_seconds": None,
           "machine_independent": {}}
    rows = gate_time_rows(db, project_id)
    tree_union = union([(parse_ts(t["created_at"]), parse_ts(t["closed_at"])) for t in total["per_tree"]])
    leaves = [n for n in nodes if n["kind"] == "leaf"]
    if rows is not None:
        exec_u = union([r["exec"] for r in rows])
        queue_u = union([r["queue"] for r in rows if r["queue"]])
        out["gate_exec_sum_seconds"] = sum(r["dur_s"] for r in rows)
        out["gate_exec_seconds"] = overlap(exec_u, tree_union) if tree_union else length(exec_u)
        out["gate_queue_wait_seconds"] = overlap(queue_u, tree_union) if tree_union else length(queue_u)
        wins = [(n["win_start"], n["win_end"]) for n in leaves if n["win_end"] is not None]
        out["gate_exec_in_leaves_seconds"] = sum(overlap(exec_u, [w]) for w in wins)
        out["gate_queue_wait_in_leaves_seconds"] = sum(overlap(queue_u, [w]) for w in wins)
        leaf_s = sum(n["active_seconds"] for n in leaves if n["active_seconds"] is not None)
        out["agent_seconds"] = max(0.0, leaf_s - out["gate_exec_in_leaves_seconds"]
                                   - out["gate_queue_wait_in_leaves_seconds"])
    # Proxy for the slot / admission wait, which no table records (see the gap below).
    firsts = []
    for n in leaves:
        starts = [parse_ts(runs[r]["created_at"]) for r in n["run_ids"] if r in runs]
        starts = [s for s in starts if s]
        created = parse_ts(n["created_at"])
        if starts and created:
            firsts.append(max(0.0, (min(starts) - created).total_seconds()))
    out["node_to_first_run_seconds"] = sum(firsts) if firsts else None
    db.gap("slot_admission_wait", "not recorded: project_slots keeps live claims only and runs has no "
           "queued/started split; node_to_first_run_seconds (node created to its first run) is an upper "
           "bound that also holds dispatch latency, and is not subtracted")
    # Normalization.
    if not samples:
        db.gap("normalization", why or "no probe samples")
    elif rows is not None:
        if probe_ref is not None:
            ref, src = probe_ref, "--probe-ref"
        else:
            ref, src = statistics.median(v for _, v in samples), "median of all probe samples (provisional)"
        out["probe"].update(ref_seconds=ref, ref_source=src)
        weighted = dur_sum = 0.0
        missing = 0
        dists = []
        for r in rows:
            value, dist = nearest_sample(samples, r["at"])
            if value is None:
                missing += 1
                continue
            dists.append(dist)
            weighted += r["dur_s"] * ref / value
            dur_sum += r["dur_s"]
        out["probe"].update(rows_normalized=len(rows) - missing, rows_unmeasured=missing,
                            max_distance_s=max(dists) if dists else None)
        if missing:
            db.gap("normalization", f"{missing} of {len(rows)} gate row(s) have no probe sample within "
                   f"{PROBE_MAX_GAP_S}s; normalized figures are null")
        elif not rows:
            db.gap("normalization", "no gate row to normalize")
        elif dur_sum > 0:
            factor = weighted / dur_sum
            out["normalization_factor"] = out["probe"]["factor"] = factor
            ge, glv = out["gate_exec_seconds"], out["gate_exec_in_leaves_seconds"]
            out["normalized_gate_exec_seconds"] = ge * factor
            q = out["gate_queue_wait_seconds"] or 0.0
            if total["compute_seconds"] is not None:
                out["normalized_compute_seconds"] = total["compute_seconds"] - ge + ge * factor
                out["normalized_compute_excl_queue_seconds"] = out["normalized_compute_seconds"] - q
            if out["agent_seconds"] is not None:
                out["normalized_leaf_seconds"] = out["agent_seconds"] + glv * factor
                out["normalized_leaf_excl_queue_seconds"] = out["normalized_leaf_seconds"]
    # What does not depend on the machine.
    turns = None
    if runs and db.need("turns", "runs", "id", "num_turns"):
        ids = sorted(runs)
        turns = sum(r[0] or 0 for i in range(0, len(ids), 500) for r in db.rows(
            f"SELECT num_turns FROM runs WHERE id IN ({marks(len(ids[i:i + 500]))})", ids[i:i + 500]))
    out["machine_independent"] = {
        "gates": gates["count"], "gate_group_runs": gates["group_runs"], "gates_red": gates["red"],
        "tokens": None, "runs": len(runs), "turns": turns, "rework": rework,
        "rescues": rescues["rescue"], "resolves": rescues["resolve"], "nodes": len(nodes),
        "leaves": len(leaves), "vcs_attempts": conflicts["vcs_attempts"],
        "conflict_attempts": conflicts["conflict_attempts"], "merge_retries": conflicts["merge_retries"]}
    return out


# ---------------------------------------------------------------------------------------------
# Report
# ---------------------------------------------------------------------------------------------


def build_report(db, project_id, label, price_table, probe=None, probe_ref=None):
    trees = load_trees(db, project_id)
    nodes = load_nodes(db, trees)
    run_ids = {r for n in nodes for r in n["run_ids"]}
    if nodes and not run_ids:
        db.gap("runs", "no run is linked to the project's nodes")
    runs = load_runs(db, run_ids)
    journal = load_journal(db, trees)
    ends = {t["id"]: tree_end(t, nodes, journal)[0] for t in trees}
    waits = load_owner_waits(db, trees, journal, ends)
    apply_windows(db, nodes, runs, journal, waits)
    total = metric_total_time(db, project_id, trees, nodes, journal, merge_end_of(db, project_id), waits)
    par = metric_parallelism(db, nodes)
    latency, latency_per_node = metric_dispatch_latency(db, nodes, runs)
    tokens = metric_tokens(db, runs, price_table)
    gates = metric_gates(db, project_id)
    fraction = metric_verification_fraction(db, gates, nodes)
    rescues = metric_rescues(db, project_id, nodes, runs)
    conflicts = metric_conflicts(db, project_id, trees)
    decisions = metric_decisions(db, trees)
    leaf_nodes = [n for n in nodes if n["kind"] == "leaf"]
    leaf_seconds = sum(n["active_seconds"] for n in leaf_nodes if n["active_seconds"] is not None)
    leaf_window_seconds = sum(n["window_seconds"] for n in leaf_nodes if n["window_seconds"] is not None)
    rework = None
    if gates["red"] is not None and rescues["rescue"] is not None:
        rework = gates["red"] + rescues["rescue"]
    split = metric_time_split(db, project_id, total, nodes, runs, gates, rework, rescues, conflicts,
                              probe if probe is not None else ([], "no --probe file given"), probe_ref)
    split["machine_independent"]["tokens"] = tokens["tokens"]
    node_rows = []
    for n in nodes:
        node_runs = [runs[r] for r in n["run_ids"] if r in runs]
        lat = latency_per_node.get(n["id"]) or []
        node_rows.append({
            "node_id": n["id"], "parent_id": n["parent_id"], "kind": n["kind"], "status": n["status"],
            "created_at": n["created_at"], "closed_at": n["closed_at"], "seconds": n["window_seconds"],
            "active_seconds": n["active_seconds"], "window_source": n["win_source"],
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
                  "leaf_seconds": leaf_seconds, "leaf_window_seconds": leaf_window_seconds},
        "parallelism": par,
        "dispatch_latency_seconds": latency,
        "tokens": tokens,
        "gates": gates,
        "verification_fraction": fraction,
        "launches": rescues,
        "conflicts": conflicts,
        "owner_decisions": decisions,
        "rework": rework,
        "time_split": split,
        "machine_independent": split["machine_independent"],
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
    "label", "project_id", "collected_at", "trees", "total_seconds", "owner_wait_seconds", "compute_seconds", "extra_trees", "nodes", "leaves",
    "leaf_seconds",
    "parallelism_max", "parallelism_mean", "dispatch_latency_median_s", "input_tokens", "output_tokens",
    "cache_read_tokens", "cache_creation_tokens", "thought_tokens", "cost_usd_table", "cost_usd_ledger",
    "gates", "gate_group_runs", "gates_red", "gate_seconds", "verification_fraction", "rescues", "resolves", "vcs_requests", "vcs_failed",
    "vcs_attempts", "vcs_resolution_attempts", "conflict_attempts", "merge_retries", "start_rebases",
    "autofmt_runs", "owner_decisions", "rework", "agent_seconds", "gate_exec_seconds",
    "gate_queue_wait_seconds", "probe_ref_seconds", "normalization_factor", "normalized_compute_seconds",
    "normalized_leaf_seconds", "gaps",
]
NODE_COLUMNS = ["label"] + list(
    ["node_id", "parent_id", "kind", "status", "created_at", "closed_at", "seconds", "active_seconds", "window_source", "runs", "changed_lines",
     "input_tokens", "output_tokens", "cache_read_tokens", "cache_creation_tokens", "dispatch_latency_mean"])


def run_row(rep):
    tok = rep["tokens"]["tokens"]
    gate_ms = rep["gates"]["total_duration_ms"]
    ts = rep["time_split"]
    return {
        "label": rep["label"], "project_id": rep["project_id"], "collected_at": rep["collected_at"],
        "trees": len(rep["trees"]), "total_seconds": rep["total_time"]["total_seconds"],
        "owner_wait_seconds": rep["total_time"]["owner_wait"]["seconds"],
        "compute_seconds": rep["total_time"]["compute_seconds"],
        "extra_trees": len(rep["total_time"]["extra_trees"]),
        "nodes": rep["nodes"]["count"], "leaves": rep["nodes"]["leaves"],
        "leaf_seconds": rep["nodes"]["leaf_seconds"],
        "parallelism_max": rep["parallelism"]["max"], "parallelism_mean": rep["parallelism"]["mean"],
        "dispatch_latency_median_s": rep["dispatch_latency_seconds"]["median"],
        "input_tokens": tok["input"], "output_tokens": tok["output"],
        "cache_read_tokens": tok["cache_read"], "cache_creation_tokens": tok["cache_creation"],
        "thought_tokens": tok["thought"], "cost_usd_table": rep["tokens"]["cost_usd_table"],
        "cost_usd_ledger": rep["tokens"]["cost_usd_ledger_crosscheck"],
        "gates": rep["gates"]["count"], "gate_group_runs": rep["gates"]["group_runs"], "gates_red": rep["gates"]["red"],
        "gate_seconds": gate_ms / 1000.0 if gate_ms is not None else None,
        "verification_fraction": rep["verification_fraction"],
        "rescues": rep["launches"]["rescue"], "resolves": rep["launches"]["resolve"],
        "vcs_requests": rep["conflicts"]["vcs_requests"], "vcs_failed": rep["conflicts"].get("vcs_failed"),
        "vcs_attempts": rep["conflicts"]["vcs_attempts"],
        "vcs_resolution_attempts": rep["conflicts"]["vcs_resolution_attempts"],
        "conflict_attempts": rep["conflicts"]["conflict_attempts"],
        "merge_retries": rep["conflicts"]["merge_retries"], "start_rebases": rep["conflicts"]["start_rebases"],
        "autofmt_runs": rep["conflicts"]["autofmt_runs"], "owner_decisions": rep["owner_decisions"]["count"],
        "rework": rep["rework"], "agent_seconds": ts["agent_seconds"],
        "gate_exec_seconds": ts["gate_exec_seconds"], "gate_queue_wait_seconds": ts["gate_queue_wait_seconds"],
        "probe_ref_seconds": ts["probe"]["ref_seconds"], "normalization_factor": ts["normalization_factor"],
        "normalized_compute_seconds": ts["normalized_compute_seconds"],
        "normalized_leaf_seconds": ts["normalized_leaf_seconds"], "gaps": "; ".join(f"{g['metric']}: {g['why']}" for g in rep["gaps"]),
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
    ap.add_argument("--probe", help="machine-speed probe CSV (iso_utc, probe_elapsed_sum_s, ..., exit_code)")
    ap.add_argument("--probe-ref", type=float,
                    help="reference probe_elapsed_sum_s (default: median of the probe file, provisional)")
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
        rep = build_report(db, args.project_id, args.run_id or args.project_id, price_table,
                           load_probe(args.probe), args.probe_ref)
    finally:
        db.conn.close()
    write_outputs(rep, args.out)
    print(f"bench_report: wrote {Path(args.out) / (rep['label'] + '.json')} ({len(rep['gaps'])} gap(s))")
    return 0


if __name__ == "__main__":
    sys.exit(main())
