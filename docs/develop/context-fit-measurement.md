---
title: Context-fit measurement
description: The verdict fractions and the devtime tick cost of the per-node context-fit cards, and what has been measured so far.
---

Delivering the per-node context-fit cards calls for two measurements: the fraction of nodes per
verdict, and the cost that ingesting tree runs adds to the devtime tick. The first was to be written
into the design document, which is read-only, so both are published here instead.

**Status on 2026-12-16: neither has been measured. Neither criterion is met.** This page holds no
number because none has been produced.

## Fraction of nodes per verdict

No fixed target: the criterion asks for the fractions and the evidence behind them.

- Window: cards with `computed_at` in [2026-11-13, 2026-11-20), the 7 days from delivery.
- Sample size: unknown.
- Why it is missing: the agent writing this page was not allowed to execute Python, so the script
  never ran. Whether the database holds cards in the window is unknown.

To produce it, on the machine that runs the daemon:

```bash
python scripts/context_fit_measure.py --since 2026-11-13 --days 7 --markdown
```

`scripts/context_fit_measure.py` opens `%LOCALAPPDATA%/nucleos/NucleOS/data/nucleos.db` read-only and
prints the node count, the count and fraction per verdict (`fit`, `under`, `over`, `split`), the
minimum, median and maximum of each signal, the number of trees and the rules versions. `--json`
prints the same as JSON.

Read the result with one caveat: recomputing a card after a rules change rewrites `computed_at`, so
a recomputed card can leave the window it was first computed in. Compare the node count and the rules
versions before trusting the fractions.

## Cost added to the devtime tick

The limit is 20%, measured before and after tree runs are ingested.

- Before and after timings: none.
- Sample size: none.
- Why it is missing: `scripts/devtime_tick_bench.py` compares samples or commands that the caller
  supplies, and the repository has no command that runs one devtime tick with tree ingestion off and
  on. It was not run.

Given one file of tick timings for each side:

```bash
python scripts/devtime_tick_bench.py --samples-without <file> --samples-with <file>
```

The script compares the medians and exits 0 within the limit, 1 over it and 2 when it cannot measure.

The Rust test `ingesting_tree_node_runs_costs_at_most_a_fifth_more` in `core/src/devtime.rs` guards
the limit on synthetic sessions, with 100 ms of slack. It prints no timings, so it is not the
before-and-after measurement the criterion asks for.
