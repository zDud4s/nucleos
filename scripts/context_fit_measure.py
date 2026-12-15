#!/usr/bin/env python3
"""Fraction of nodes per context-fit verdict (spec 2026-11-12-encaixe-de-contexto-por-no-design, criterion 20).

Read-only over the daemon database: opens it with `mode=ro` and only runs SELECTs on
`node_context_fit`. A card with no verdicts is `fit`; a node with two verdicts counts in both, so
the verdict fractions can add to more than 1. No target is applied: this only measures.

Window: `computed_at` in [--since, --since + --days). Default: 2026-11-13 plus 7 days (land 576).
Reports node count, count and fraction per verdict, evidence per verdict (how many cards fired each
signal, with min/median/max of the value seen), the trees included and the rules_versions seen.
Prints no prompt text; tree ids are printed only with --list-trees.

Usage: python scripts/context_fit_measure.py [--db PATH] [--since ISO] [--days N] [--list-trees] [--json]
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
DEFAULT_SINCE = "2026-11-13"
DEFAULT_DAYS = 7
VERDICTS = ("fit", "under", "over", "split")
SIGNAL_VERDICT = {"u": "under", "o": "over", "s": "split"}


def connect_ro(path):
    uri = "file:" + path.replace("\\", "/") + "?mode=ro"
    return sqlite3.connect(uri, uri=True)


def parse_day(text):
    dt = datetime.fromisoformat(text)
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=timezone.utc)
    return dt


def median(values):
    s = sorted(values)
    n = len(s)
    return s[n // 2] if n % 2 else (s[n // 2 - 1] + s[n // 2]) / 2


def measure(conn, start, end):
    rows = conn.execute(
        "SELECT node_id, tree_id, verdicts, evidence, rules_version FROM node_context_fit "
        "WHERE computed_at >= ? AND computed_at < ?",
        (start.isoformat(), end.isoformat()),
    ).fetchall()
    counts = {v: 0 for v in VERDICTS}
    signals = {}
    trees, versions = set(), {}
    for _node, tree, verdicts, evidence, version in rows:
        trees.add(tree)
        versions[version] = versions.get(version, 0) + 1
        found = json.loads(verdicts or "[]")
        for v in found or ["fit"]:
            counts[v] = counts.get(v, 0) + 1
        for e in json.loads(evidence or "[]"):
            sig = e.get("signal")
            if not sig:
                continue
            entry = signals.setdefault(sig, {"verdict": SIGNAL_VERDICT.get(sig[0], "split"), "values": [], "threshold": e.get("threshold")})
            if isinstance(e.get("value"), (int, float)):
                entry["values"].append(e["value"])
    total = len(rows)
    evidence = {}
    for sig, entry in sorted(signals.items()):
        vals = entry["values"]
        evidence[sig] = {
            "verdict": entry["verdict"],
            "cards": len(vals),
            "threshold": entry["threshold"],
            "value_min": min(vals) if vals else None,
            "value_median": median(vals) if vals else None,
            "value_max": max(vals) if vals else None,
        }
    return {
        "window_start": start.isoformat(),
        "window_end": end.isoformat(),
        "nodes": total,
        "verdicts": {
            v: {"nodes": n, "fraction": (n / total if total else None)} for v, n in counts.items()
        },
        "evidence": evidence,
        "trees": len(trees),
        "tree_ids": sorted(trees),
        "rules_versions": {str(k): v for k, v in sorted(versions.items())},
    }


def render(result, list_trees):
    lines = [
        f"window: {result['window_start']} .. {result['window_end']} (end exclusive)",
        f"nodes: {result['nodes']}",
        f"trees: {result['trees']}",
        f"rules_version (cards per version): {result['rules_versions'] or 'none'}",
    ]
    for v, d in result["verdicts"].items():
        frac = "n/a" if d["fraction"] is None else f"{d['fraction']:.3f}"
        lines.append(f"verdict {v}: {d['nodes']} nodes, fraction {frac}")
    for sig, d in result["evidence"].items():
        lines.append(
            f"evidence {sig} ({d['verdict']}): {d['cards']} cards, threshold {d['threshold']}, "
            f"value min/median/max {d['value_min']}/{d['value_median']}/{d['value_max']}"
        )
    if list_trees:
        lines.append("tree ids: " + ", ".join(result["tree_ids"]))
    return "\n".join(lines)


def render_markdown(result):
    """Block for spec section 10 (criterion 11). No target: the numbers only."""
    lines = [
        f"- **Critério 11, medição ({result['window_start'][:10]} a {result['window_end'][:10]}, fim exclusivo):** "
        f"{result['nodes']} nós em {result['trees']} árvores; sem meta fixa (a meta decide-se com estes dados).",
        "",
        "  | veredicto | nós | fração |",
        "  |---|---|---|",
    ]
    for v, d in result["verdicts"].items():
        frac = "n/a" if d["fraction"] is None else f"{d['fraction']:.1%}"
        lines.append(f"  | {v} | {d['nodes']} | {frac} |")
    lines += ["", "  Um nó com dois veredictos conta nos dois; sem veredicto conta como `fit`."]
    if result["evidence"]:
        lines += ["", "  | sinal | veredicto | fichas | limiar | valor min/mediana/máx |", "  |---|---|---|---|---|---|"]
        for sig, d in result["evidence"].items():
            lines.append(
                f"  | {sig} | {d['verdict']} | {d['cards']} | {d['threshold']} | "
                f"{d['value_min']}/{d['value_median']}/{d['value_max']} |"
            )
    lines += ["", f"  rules_version (fichas por versão): {result['rules_versions'] or 'nenhuma'}."]
    return "\n".join(lines)


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--db", default=DEFAULT_DB)
    ap.add_argument("--since", default=DEFAULT_SINCE)
    ap.add_argument("--days", type=int, default=DEFAULT_DAYS)
    ap.add_argument("--list-trees", action="store_true")
    ap.add_argument("--json", action="store_true")
    ap.add_argument("--markdown", action="store_true", help="block ready to paste into the spec (criterion 11)")
    args = ap.parse_args(argv)
    if not os.path.exists(args.db):
        print(f"database not found: {args.db}", file=sys.stderr)
        return 2
    start = parse_day(args.since)
    end = start + timedelta(days=args.days)
    try:
        result = measure(connect_ro(args.db), start, end)
    except sqlite3.Error as e:
        print(f"cannot read the database: {e}", file=sys.stderr)
        return 2
    if not args.list_trees:
        result = {k: v for k, v in result.items() if k != "tree_ids"} | {"tree_ids": []}
    if args.markdown:
        print(render_markdown(result))
    else:
        print(json.dumps(result, indent=2) if args.json else render(result, args.list_trees))
    return 0


if __name__ == "__main__":
    sys.exit(main())
