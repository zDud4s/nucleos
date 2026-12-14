#!/usr/bin/env python3
"""Devtime tick duration with and without tree-run ingestion (spec 2026-11-12-encaixe-de-contexto-por-no-design, criterion 12).

Reports the percentage difference of the median tick duration (with vs without tree-run ingestion)
and exits 1 when it is above --max-pct (default 20). Exit 2 means it could not measure.

The tick is measured from outside, so it needs one of two inputs per side:
  --cmd-without CMD --cmd-with CMD       run each command --runs times (alternating) and time it;
  --samples-without F --samples-with F   files with one duration in ms per line (or a JSON list).
The commands are the caller's: any one-shot that runs a devtime tick with tree ingestion off / on.
Reads no database and prints no prompt text.

Usage: python scripts/devtime_tick_bench.py (--cmd-without C --cmd-with C | --samples-without F --samples-with F)
       [--runs N] [--max-pct 20] [--json]
"""
import argparse
import json
import shlex
import subprocess
import sys
import time

DEFAULT_MAX_PCT = 20.0


def median(values):
    s = sorted(values)
    n = len(s)
    return s[n // 2] if n % 2 else (s[n // 2 - 1] + s[n // 2]) / 2


def load_samples(path):
    with open(path, encoding="utf-8") as f:
        text = f.read().strip()
    if text.startswith("["):
        return [float(x) for x in json.loads(text)]
    return [float(line) for line in text.splitlines() if line.strip()]


def time_cmd(cmd):
    started = time.perf_counter()
    subprocess.run(shlex.split(cmd), check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    return (time.perf_counter() - started) * 1000.0


def run_alternating(without, with_, runs):
    a, b = [], []
    for _ in range(runs):
        a.append(time_cmd(without))
        b.append(time_cmd(with_))
    return a, b


def compare(without, with_, max_pct):
    base, new = median(without), median(with_)
    pct = ((new - base) / base * 100.0) if base > 0 else None
    return {
        "samples_without": len(without),
        "samples_with": len(with_),
        "median_ms_without": base,
        "median_ms_with": new,
        "difference_pct": pct,
        "max_pct": max_pct,
        "ok": pct is not None and pct <= max_pct,
    }


def render(r):
    pct = "n/a" if r["difference_pct"] is None else f"{r['difference_pct']:+.1f}%"
    return "\n".join(
        [
            f"tick median without tree ingestion: {r['median_ms_without']:.2f} ms ({r['samples_without']} samples)",
            f"tick median with tree ingestion:    {r['median_ms_with']:.2f} ms ({r['samples_with']} samples)",
            f"difference: {pct} (limit +{r['max_pct']:g}%)",
            "result: " + ("ok" if r["ok"] else "FAIL"),
        ]
    )


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--cmd-without")
    ap.add_argument("--cmd-with")
    ap.add_argument("--samples-without")
    ap.add_argument("--samples-with")
    ap.add_argument("--runs", type=int, default=20)
    ap.add_argument("--max-pct", type=float, default=DEFAULT_MAX_PCT)
    ap.add_argument("--json", action="store_true")
    args = ap.parse_args(argv)
    try:
        if args.cmd_without and args.cmd_with:
            without, with_ = run_alternating(args.cmd_without, args.cmd_with, args.runs)
        elif args.samples_without and args.samples_with:
            without, with_ = load_samples(args.samples_without), load_samples(args.samples_with)
        else:
            print("give --cmd-without and --cmd-with, or --samples-without and --samples-with", file=sys.stderr)
            return 2
        if not without or not with_:
            print("no samples", file=sys.stderr)
            return 2
    except (OSError, ValueError, subprocess.SubprocessError) as e:
        print(f"cannot measure: {e}", file=sys.stderr)
        return 2
    result = compare(without, with_, args.max_pct)
    print(json.dumps(result, indent=2) if args.json else render(result))
    return 0 if result["ok"] else 1


if __name__ == "__main__":
    sys.exit(main())
