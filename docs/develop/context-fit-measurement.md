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
- Why it is missing: on 2026-12-16 the command below was refused twice by the permission hook of the
  unattended run that was asked to publish the result ("unrecognized shell commands and code
  execution require approval"), first chained with `date` and then on its own. The script never ran,
  so whether the database holds cards in the window is unknown.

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

- Live timing: **not taken**. No devtime tick of the running daemon has been timed before and after
  tree runs were ingested.
- Synthetic timing: none published; the sample output described below has not been run yet.

The Rust test `ingesting_tree_node_runs_costs_at_most_a_fifth_more` in `core/src/devtime.rs` guards
the limit. It times one ingestion cycle over 12 synthetic sessions, first as plain sessions with no
tree runs, then as sessions bound to tree nodes, and fails when the best bound time exceeds the best
plain time by more than 20% plus 100 ms. It is `#[ignore]`d, because wall-clock ratios fail on a
loaded machine: the suite does not run it, so run it by hand (command below, on a quiet machine)
after changing the ingestion cycle. Two limits of that guard: on cycles shorter than 500 ms the
100 ms slack allows more than 20%, and it times the ingestion cycle, not the whole tick.

To get the timings behind it, point `DEVTIME_TICK_SAMPLES` at an existing directory, run the test and
compare the two files it writes there (eight samples each, no slack):

```bash
DEVTIME_TICK_SAMPLES=<dir> cargo test -p nucleos-app ingesting_tree_node_runs_costs_at_most_a_fifth_more -- --ignored
python scripts/devtime_tick_bench.py --samples-without <dir>/without.txt --samples-with <dir>/with.txt
```

The script compares the medians and exits 0 within the limit, 1 over it and 2 when it cannot measure.
These are real timings of synthetic sessions, so they do not replace the live measurement.
