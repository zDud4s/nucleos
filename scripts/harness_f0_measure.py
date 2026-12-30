#!/usr/bin/env python3
"""Profitability of a Haiku-then-Sonnet cascade for tree leaves (harness spec, F0(d)).

Read-only over the daemon SQLite history: the database is opened with mode=ro, no
model is run, and the only file written is the markdown report (--report).

    python scripts/harness_f0_measure.py
    python scripts/harness_f0_measure.py --db <nucleos.db> --days 30 --report -

The report holds aggregates only: no paths, goals, project names or ids.
"""

import argparse
import datetime as dt
import json
import os
import re
import sqlite3
import statistics
import sys

# USD per million tokens, Anthropic first-party list prices.
PRICE_SOURCE = (
    "Anthropic first-party list prices as cached in the Claude Code `claude-api` skill, "
    "table dated 2026-12-10; the Haiku long-prompt tier and the cache-write multipliers "
    "match the price fixtures in core/src/price_refresh/parse.rs. The live pricing page "
    "was NOT re-checked"
)
SONNET = {"input": 2.0, "output": 10.0, "cache_read": 0.10, "cache_write": 2.5, "cache_write_1h": 4.0}
HAIKU_LOW = {"input": 0.10, "output": 0.50, "cache_read": 0.01, "cache_write": 0.125, "cache_write_1h": 0.20}
HAIKU_HIGH = {"input": 0.50, "output": 2.50, "cache_read": 0.05, "cache_write": 0.625, "cache_write_1h": 1.0}
HAIKU_TIER_PROMPT = 100_000  # above this, the whole request is billed at the high tier
CLASSES = ("input", "cache_write", "cache_write_1h", "cache_read", "output")

SEED_COST_GB = 8.0  # core/src/tree_job/budget.rs
DOCS_LAYER = "docs"
THRESHOLD = 0.10  # owner decision 5: stop if S_max(p=0.9) < 10% of total leaf spend
P_CENTRAL = 0.90
P_GRID = (0.70, 0.80, 0.90, 0.95, 1.00)
G_GRID = (0.0, 0.25, 0.5, 1.0, 3.0)
MIN_SAMPLE = 5


def default_db():
    base = os.environ.get("NUCLEOS_DATA_DIR")
    if not base:
        base = os.path.join(os.environ.get("LOCALAPPDATA", ""), "nucleos", "NucleOS", "data")
    return os.path.join(base, "nucleos.db")


def default_report():
    return os.path.expanduser(
        "~/.nucleos/projects/nucleos/specs/2026-12-24-harness-f0d-rentabilidade.md"
    )


def connect_ro(path):
    conn = sqlite3.connect("file:" + os.path.abspath(path).replace("\\", "/") + "?mode=ro", uri=True)
    conn.row_factory = sqlite3.Row
    return conn


def columns(conn, table):
    return {row[1] for row in conn.execute("PRAGMA table_info(%s)" % table)}


def rows(conn, table, wanted, where="", params=()):
    """Dicts for `wanted`; a column this database lacks reads as None."""
    have = columns(conn, table)
    if not have:
        return []
    select = ", ".join(c if c in have else "NULL AS " + c for c in wanted)
    return [dict(r) for r in conn.execute("SELECT %s FROM %s %s" % (select, table, where), params)]


def parse_time(text):
    if not text:
        return None
    # Before Python 3.11 fromisoformat rejects the 9 fraction digits chrono writes.
    text = re.sub(r"(\.\d{6})\d+", r"\1", str(text).replace("Z", "+00:00"))
    try:
        value = dt.datetime.fromisoformat(text)
    except ValueError:
        return None
    return value if value.tzinfo else value.replace(tzinfo=dt.timezone.utc)


def load_json(text, fallback):
    try:
        value = json.loads(text) if text else fallback
    except (ValueError, TypeError):
        return fallback
    return value if isinstance(value, type(fallback)) else fallback


def median(values):
    return statistics.median(values) if values else None


def mean(values):
    return statistics.fmean(values) if values else None


# ---------------------------------------------------------------- tokens, prices


def request_usages(conn, run_id):
    """One usage per API request (deduped by message id), plus the models seen."""
    found, models = {}, []
    if not columns(conn, "run_events"):
        return [], models
    query = "SELECT seq, payload FROM run_events WHERE run_id = ? AND kind = 'assistant' ORDER BY seq"
    for seq, payload in conn.execute(query, (run_id,)):
        data = load_json(payload, {})
        message = data.get("message") if isinstance(data.get("message"), dict) else data
        usage = message.get("usage")
        if not isinstance(usage, dict):
            continue
        if message.get("model"):
            models.append(message["model"])
        split = usage.get("cache_creation") if isinstance(usage.get("cache_creation"), dict) else {}
        written = usage.get("cache_creation_input_tokens") or 0
        long_write = split.get("ephemeral_1h_input_tokens") or 0
        found[message.get("id") or "seq-%s" % seq] = {
            "input": usage.get("input_tokens") or 0,
            "cache_write": max(written - long_write, 0),
            "cache_write_1h": long_write,
            "cache_read": usage.get("cache_read_input_tokens") or 0,
            "output": usage.get("output_tokens") or 0,
        }
    return list(found.values()), models


def run_totals(run, usages):
    """Token totals of a run; the runs row is authoritative, events fill its gaps."""
    seen = {c: sum(u[c] for u in usages) for c in CLASSES}
    written = run["cache_creation_tokens"]
    written_seen = seen["cache_write"] + seen["cache_write_1h"]
    if written is None:
        written = written_seen
    if written_seen:
        long_share = seen["cache_write_1h"] / written_seen
    else:
        long_share = 1.0 if "1h" in str(run["cache_ttl"] or "") else 0.0
    pick = lambda column, cls: run[column] if run[column] is not None else seen[cls]
    return {
        "input": pick("input_tokens", "input"),
        "cache_write": written * (1 - long_share),
        "cache_write_1h": written * long_share,
        "cache_read": pick("cache_read_tokens", "cache_read"),
        "output": pick("output_tokens", "output"),
    }


def dollars(tokens, price):
    return sum(tokens[c] * price[c] for c in CLASSES) / 1e6


def haiku_dollars(totals, usages, context_peak):
    """Haiku list cost, tier chosen per request; each class rescaled to the run total
    (stream usage under-reports output). Without events the peak picks the tier."""
    if not usages:
        high = (context_peak or 0) > HAIKU_TIER_PROMPT
        return dollars(totals, HAIKU_HIGH if high else HAIKU_LOW)
    seen = {c: sum(u[c] for u in usages) for c in CLASSES}
    high_part = {c: 0 for c in CLASSES}
    for usage in usages:
        prompt = sum(usage[c] for c in CLASSES if c != "output")
        if prompt > HAIKU_TIER_PROMPT:
            for c in CLASSES:
                high_part[c] += usage[c]
    all_high = sum(high_part.values()) / max(sum(seen.values()), 1)
    cost = 0.0
    for c in CLASSES:
        share = high_part[c] / seen[c] if seen[c] else all_high
        cost += totals[c] * (share * HAIKU_HIGH[c] + (1 - share) * HAIKU_LOW[c])
    return cost / 1e6


# ---------------------------------------------------------------- classifier


def spec_path_from_goal(goal):
    """Same rule as core's autonomy_rules::spec_path_from_goal."""
    goal = goal or ""
    prefix = "Finish the spec at "
    if goal.startswith(prefix):
        rest = goal[len(prefix):]
        cut = rest.find(" (")
        parts = rest.split()
        token = rest[:cut] if cut >= 0 else (parts[0] if parts else "")
    else:
        parts = goal.split()
        token = parts[0] if parts else ""
    token = token.strip("`\"',;()").replace("\\", "/")
    if token.endswith(".md") and ("specs/" in token or "plans/" in token):
        return token
    return None


def docs_only(paths):
    return all(p.replace("\\", "/").startswith("docs/") or p.lower().endswith(".md") for p in paths)


def reasons_not_easy(node, branch, costs, special_keys):
    """Why a leaf is not easy; empty means easy. Unknown counts against it."""
    reasons = []
    paths = load_json(node["owned_paths"], []) or (branch or {}).get("paths") or []
    if not paths:
        reasons.append("owned paths unknown")
    elif len(paths) > 3:
        reasons.append("more than 3 owned paths")
    if branch is None:
        reasons.append("no manifest branch: layer and base unknown")
    else:
        layer = branch.get("layer")
        if not layer:
            reasons.append("layer unknown")
        elif layer == DOCS_LAYER:
            if not docs_only(paths):
                reasons.append("ambiguous docs layer")
        else:
            # A JSON null cost is "unmeasured" and reads as the seed, as in budget.rs.
            measured = {
                k: v for k, v in costs.items()
                if k != DOCS_LAYER and isinstance(v, (int, float))
            }
            own = measured.get(layer, SEED_COST_GB)
            if own > min(list(measured.values()) + [own]):
                reasons.append("layer is not the cheapest on disk")
        if branch.get("base"):
            reasons.append("has a base branch (merge state at launch unknown)")
    if spec_path_from_goal(node["goal"]):
        reasons.append("spec dependency")
    title = (node["title"] or "").lower()
    if any(k.startswith(("resolve-", "finalfix-")) for k in special_keys) or re.search(
        r"conflict|final[ -]?fix|finalfix", title
    ):
        reasons.append("conflict resolution or final fix")
    return reasons


# ---------------------------------------------------------------- measurement


def fnv_caller(job_id):
    """core's tree_job::landing::scope_caller_id."""
    value = 0xCBF29CE484222325
    for byte in str(job_id).encode():
        value = ((value ^ byte) * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    return (value & 0x3FFFFFFFFFFFFFFF) | (1 << 40)


def plan_run_ids(value):
    if isinstance(value, dict):
        for key, item in value.items():
            if key == "run_id" and isinstance(item, int):
                yield item
            else:
                yield from plan_run_ids(item)
    elif isinstance(value, list):
        for item in value:
            yield from plan_run_ids(item)


def gate_samples(conn, job_ids, since):
    """Execution seconds and request-to-finish seconds of each tree gate request."""
    callers = {"job:%d" % fnv_caller(j) for j in job_ids}
    requests = [
        r
        for r in rows(conn, "verify_requests", ("id", "caller", "created_at", "plan"))
        if r["caller"] in callers and (parse_time(r["created_at"]) or since) >= since
    ]
    runs = rows(
        conn, "verify_runs", ("id", "origin", "origin_id", "duration_ms", "finished_at")
    )
    by_id = {r["id"]: r for r in runs}
    by_origin = {}
    for r in runs:
        if r["origin"] in ("verify", "gate"):
            by_origin.setdefault(str(r["origin_id"]), set()).add(r["id"])
    execution, wall, missing = [], [], 0
    for request in requests:
        ids = set(by_origin.get(str(request["id"]), ()))
        try:
            ids.update(plan_run_ids(json.loads(request["plan"] or "null")))
        except ValueError:
            pass
        units = [by_id[i] for i in ids if i in by_id]
        timed = [u["duration_ms"] for u in units if u["duration_ms"] is not None]
        if not timed:
            missing += 1
            continue
        execution.append(sum(timed) / 1000)
        created = parse_time(request["created_at"])
        ends = [t for t in (parse_time(u["finished_at"]) for u in units) if t]
        if created and ends and max(ends) > created:
            wall.append((max(ends) - created).total_seconds())
    return {"requests": len(requests), "missing": missing, "execution": execution, "wall": wall}


def measure(conn, days, now):
    since = now - dt.timedelta(days=days)
    nodes = {
        n["id"]: n
        for n in rows(
            conn, "work_nodes",
            ("id", "kind", "title", "goal", "owned_paths", "run_id", "tree_job_id", "parent_id"),
        )
    }
    leaf_of_run = {}
    for link in rows(conn, "work_node_runs", ("node_id", "run_id")):
        leaf_of_run[str(link["run_id"])] = link["node_id"]
    for node in nodes.values():
        if node["run_id"] is not None:
            leaf_of_run.setdefault(str(node["run_id"]), node["id"])
    leaf_of_run = {
        r: n for r, n in leaf_of_run.items() if n in nodes and nodes[n]["kind"] == "leaf"
    }

    branches, costs_of, job_ids = {}, {}, []
    for job in rows(conn, "tree_jobs", ("id", "manifest", "updated_at")):
        job_ids.append(job["id"])
        manifest = load_json(job["manifest"], {})
        costs = manifest.get("costs_gb") or {}
        for branch in (manifest.get("branches") or {}).values():
            if branch.get("node_id"):
                branches[branch["node_id"]] = branch
                costs_of[branch["node_id"]] = costs

    special = {}
    for t in rows(conn, "tree_transitions", ("node_id", "key")):
        special.setdefault(t["node_id"], []).append(t["key"] or "")

    attempts = []
    wanted = (
        "id", "created_at", "completed_at", "status", "model", "cost_usd", "input_tokens",
        "output_tokens", "cache_read_tokens", "cache_creation_tokens", "context_peak", "cache_ttl",
    )
    oldest = None
    for run in rows(conn, "runs", wanted):
        created = parse_time(run["created_at"])
        if created and (oldest is None or created < oldest):
            oldest = created
        node_id = leaf_of_run.get(str(run["id"]))
        if not node_id or not created or created < since:
            continue
        usages, seen_models = request_usages(conn, run["id"])
        model = str(run["model"] or (seen_models and max(set(seen_models), key=seen_models.count)) or "")
        totals = run_totals(run, usages)
        has_tokens = sum(totals.values()) > 0
        spend, source = run["cost_usd"], "recorded"
        if spend is None:
            family = model.lower()
            if has_tokens and "sonnet" in family:
                spend, source = dollars(totals, SONNET), "estimated"
            elif has_tokens and "haiku" in family:
                spend, source = haiku_dollars(totals, usages, run["context_peak"]), "estimated"
            else:
                spend, source = 0.0, "unpriced"
        done = parse_time(run["completed_at"])
        attempts.append({
            "node": node_id,
            "spend": spend,
            "source": source,
            "model": model,
            "completed": run["status"] == "completed",
            "seconds": (done - created).total_seconds() if done else None,
            "sonnet": dollars(totals, SONNET) if has_tokens else None,
            "haiku": haiku_dollars(totals, usages, run["context_peak"]) if has_tokens else None,
            "recorded": run["cost_usd"],
            "per_request": bool(usages),
        })

    leaves = {a["node"] for a in attempts}
    verdicts = {
        n: reasons_not_easy(nodes[n], branches.get(n), costs_of.get(n, {}), special.get(n, []))
        for n in leaves
    }
    easy = {n for n, why in verdicts.items() if not why}
    loose = {
        n for n in leaves
        if 0 < len(load_json(nodes[n]["owned_paths"], []) or branches.get(n, {}).get("paths") or []) <= 3
        and "conflict resolution or final fix" not in verdicts[n]
    }

    total = sum(a["spend"] for a in attempts)
    share = sum(a["spend"] for a in attempts if a["node"] in easy) / total if total else None
    loose_share = sum(a["spend"] for a in attempts if a["node"] in loose) / total if total else None

    comparable = [
        a for a in attempts
        if "sonnet" in a["model"].lower() and a["completed"] and a["sonnet"]
    ]
    easy_comparable = [a for a in comparable if a["node"] in easy]
    sample, sample_name = easy_comparable, "completed Sonnet runs of easy leaves"
    if len(sample) < MIN_SAMPLE:
        sample, sample_name = comparable, "ALL completed Sonnet leaf runs (too few easy ones)"
    c_s = mean([a["sonnet"] for a in sample])
    c_h = mean([a["haiku"] for a in sample])
    priced_recorded = [a for a in comparable if a["recorded"]]
    check = None
    if priced_recorded:
        check = sum(a["recorded"] for a in priced_recorded) / sum(a["sonnet"] for a in priced_recorded)

    gates = gate_samples(conn, job_ids, since)
    attempt_seconds = [a["seconds"] for a in sample if a["seconds"] and a["seconds"] > 0]

    # Branch gate verdicts of leaves: the only first-pass signal the history holds.
    first_pass = {}
    applications, gated_leaves = 0, 0
    for n in leaves:
        branch = branches.get(n)
        if not branch:
            continue
        entries = [g for g in branch.get("gates") or [] if g.get("verdict") in ("green", "red")]
        if not entries:
            continue
        gated_leaves += 1
        applications += len(entries)
        group = "easy" if n in easy else "not easy"
        passed, seen = first_pass.get(group, (0, 0))
        ok = entries[0]["verdict"] == "green" and not branch.get("fix_attempts")
        first_pass[group] = (passed + ok, seen + 1)

    reason_table = {}
    for n, why in verdicts.items():
        spend = sum(a["spend"] for a in attempts if a["node"] == n)
        for reason in why:
            count, money = reason_table.get(reason, (0, 0.0))
            reason_table[reason] = (count + 1, money + spend)

    return {
        "since": since, "now": now, "days": days, "oldest_run": oldest,
        "attempts": len(attempts), "leaves": len(leaves), "easy": len(easy),
        "total": total, "share": share, "loose_share": loose_share,
        "estimated": sum(a["source"] == "estimated" for a in attempts),
        "unpriced": sum(a["source"] == "unpriced" for a in attempts),
        "sample": len(sample), "sample_name": sample_name,
        "per_request": sum(a["per_request"] for a in sample),
        "c_s": c_s, "c_h": c_h, "r": c_h / c_s if c_s else None, "check": check,
        "gates": gates, "attempt_seconds": median(attempt_seconds),
        "first_pass": first_pass, "applications": applications, "gated_leaves": gated_leaves,
        "reasons": reason_table,
    }


# ---------------------------------------------------------------- report


def p_star(r, g):
    return (r + g) / (1 + g)


def s_max(share, r, g, p):
    return share * (1 - (r + g + (1 - p) * (1 + g)) / (1 + g))


def central_g(m):
    gates, attempt = m["gates"], m["attempt_seconds"]
    seconds = median(gates["wall"]) or median(gates["execution"])
    return seconds / attempt if seconds and attempt else None


def decide(m):
    r, share, g = m["r"], m["share"], central_g(m)
    if r is None or share is None:
        return "INCONCLUSIVE", "r or the addressable share could not be measured"
    ceiling = s_max(share, r, 0.0, P_CENTRAL)
    if ceiling < THRESHOLD:
        return "STOP", "even with a free gate (G = 0) S_max = %s, below 10%%; no choice of G changes it" % pct(ceiling)
    if g is None:
        return "INCONCLUSIVE", "S_max reaches the threshold at G = 0 and no gate duration was found to set G"
    value = s_max(share, r, g, P_CENTRAL)
    if value < THRESHOLD:
        return "STOP", "S_max = %s at the measured G = %.2f (it would be %s with a free gate, so this depends on how G is priced)" % (pct(value), g, pct(ceiling))
    return "GO", "S_max = %s at the measured G = %.2f" % (pct(value), g)


def pct(value):
    return "n/a" if value is None else "%.1f%%" % (100 * value)


def num(value, form="%.3f"):
    return "n/a" if value is None else form % value


def render(m):
    r, share, g = m["r"], m["share"], central_g(m)
    verdict, why = decide(m)
    gates = m["gates"]
    out = [
        "# Harness F0(d): profitability of the cascade",
        "",
        "Generated %s by `scripts/harness_f0_measure.py`; window: runs created since %s (%d days). Database opened read-only; no model was run."
        % (m["now"].date(), m["since"].date(), m["days"]),
        "",
        "## Decision: %s" % verdict,
        "",
        why + ". Owner threshold: stop if S_max (p = 90%) < 10% of total leaf spend.",
        "",
        "| quantity | value |",
        "|---|---|",
        "| r = c_h / c_s | %s |" % num(r),
        "| G (gate, in units of c_s) | %s |" % num(g, "%.2f"),
        "| p* = (r + G) / (1 + G) | %s |" % pct(None if r is None or g is None else p_star(r, g)),
        "| addressable share | %s |" % pct(share),
        "| S_max (p = 90%%) | %s |" % pct(None if None in (r, g, share) else s_max(share, r, g, P_CENTRAL)),
        "",
        "## Data",
        "",
        "- %d leaf attempts over %d leaves; total leaf spend USD %.2f (%d attempts without a recorded cost estimated from tokens, %d with no cost and nothing to price)."
        % (m["attempts"], m["leaves"], m["total"], m["estimated"], m["unpriced"]),
        "- Oldest run in the database: %s. If it is later than the window start, the window is shorter than stated; archived history is not read."
        % (m["oldest_run"].date() if m["oldest_run"] else "none"),
        "- Leaves that were agents inside another session, not daemon runs, are not in `runs` and are not counted.",
        "",
        "## r (approximation)",
        "",
        "Measured Sonnet tokens of comparable leaves (input, cache creation, cache read, output), each priced at both list prices. It assumes Haiku would use the same tokens in the same number of turns and with the same tokenizer; a weaker model that takes more turns makes r larger.",
        "",
        "- Sample: %d %s; %d with per-request usage (Haiku tier applied per request), the rest by context peak."
        % (m["sample"], m["sample_name"], m["per_request"]),
        "- Mean per attempt: c_s = USD %s, c_h = USD %s, r = %s." % (num(m["c_s"], "%.4f"), num(m["c_h"], "%.4f"), num(r)),
        "- Sanity check: recorded cost / Sonnet list price over comparable runs = %s (far from 1 means the price table or the token columns are off)." % num(m["check"], "%.2f"),
        "- Prices, USD per MTok (input / output / cache write 5m / 1h / cache read): Sonnet 5.6 2 / 10 / 2.5 / 4 / 0.10; Haiku 5.5 up to 100k prompt 0.10 / 0.50 / 0.125 / 0.20 / 0.01, above 0.50 / 2.50 / 0.625 / 1.0 / 0.05.",
        "- Source: %s." % PRICE_SOURCE,
        "",
        "## G",
        "",
        "The gate runs no model, so it has no money cost in the history. It is priced here **by time**: G = median gate wall-clock (request to last unit finished, queue included) / median wall-clock of a Sonnet attempt in the sample. This is a choice, not a measurement of money; G = 0 is the money-only reading.",
        "",
        "- Tree gate requests in the window: %d, of which %d have no timed unit." % (gates["requests"], gates["missing"]),
        "- Median gate execution (sum of units): %s s; median gate wall-clock: %s s; median Sonnet attempt: %s s."
        % (num(median(gates["execution"]), "%.0f"), num(median(gates["wall"]), "%.0f"), num(m["attempt_seconds"], "%.0f")),
        "- Gate applications per gated leaf: %s (%d over %d leaves)."
        % (num(m["applications"] / m["gated_leaves"] if m["gated_leaves"] else None, "%.2f"), m["applications"], m["gated_leaves"]),
        "- Missing from the history: a price for gate machine time; a duration on the manifest gate entries; a gate that judges one leaf attempt alone (tree gates judge a branch, and include units reused from cache); the context cost of an agent waiting on a gate.",
        "",
        "## Addressable share (F2 easy-leaf classifier)",
        "",
        "- Easy: %d of %d leaves; share of leaf spend %s." % (m["easy"], m["leaves"], pct(share)),
        "- Looser bound (only at most 3 owned paths and not conflict resolution / final fix): %s." % pct(m["loose_share"]),
        "",
        "| reason a leaf is not easy (they overlap) | leaves | USD |",
        "|---|---|---|",
    ]
    for reason, (count, money) in sorted(m["reasons"].items(), key=lambda kv: -kv[1][1]):
        out.append("| %s | %d | %.2f |" % (reason, count, money))
    out += [
        "",
        "Not reconstructable or approximated: whether the base was still unmerged at launch (any base counts as not easy); layer and base of leaves with no manifest branch (not easy); disk costs as they were at launch (the manifest's last values are used); conflict resolution and final fix are recognised from transition keys and titles only; task size is not used.",
        "",
        "First gate green with no fix attempt, by class (to check the classifier separates easy from hard):",
        "",
    ]
    for group in ("easy", "not easy"):
        passed, seen = m["first_pass"].get(group, (0, 0))
        out.append("- %s: %d/%d (%s)" % (group, passed, seen, pct(passed / seen if seen else None)))
    out += ["", "## Sensitivity", ""]
    if r is None or share is None:
        out.append("Not computable.")
    else:
        grid = sorted(set(G_GRID) | ({round(g, 2)} if g is not None else set()))
        for title, used in (("classifier share", share), ("looser share", m["loose_share"])):
            out += [
                "S_max with the %s (%s):" % (title, pct(used)),
                "",
                "| G | p* | " + " | ".join("p=%d%%" % round(p * 100) for p in P_GRID) + " |",
                "|---" * (len(P_GRID) + 2) + "|",
            ]
            for value in grid:
                cells = " | ".join(pct(s_max(used, r, value, p)) for p in P_GRID)
                out.append("| %.2f | %s | %s |" % (value, pct(p_star(r, value)), cells))
            out.append("")
        out.append("A negative S_max means the cascade costs more than Sonnet alone. S_max is a ceiling: it takes an optimistic p.")
    return "\n".join(out) + "\n"


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--db", default=default_db(), help="daemon SQLite database (opened read-only)")
    parser.add_argument("--days", type=int, default=30)
    parser.add_argument("--report", default=default_report(), help="markdown output; '-' for stdout only")
    args = parser.parse_args(argv)
    if not os.path.isfile(args.db):
        print("database not found: %s" % args.db, file=sys.stderr)
        return 2
    conn = connect_ro(args.db)
    try:
        report = render(measure(conn, args.days, dt.datetime.now(dt.timezone.utc)))
    finally:
        conn.close()
    if args.report != "-":
        with open(args.report, "w", encoding="utf-8", newline="\n") as handle:
            handle.write(report)
    sys.stdout.buffer.write(report.encode("utf-8"))
    return 0


if __name__ == "__main__":
    sys.exit(main())
