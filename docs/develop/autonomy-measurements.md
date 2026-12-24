---
title: Autonomy measurements
description: The readings that decide whether the tree-autonomy changes stay, their baselines, and how to take each reading again.
---

These are the readings that decide whether the tree-autonomy changes stay. They also say how to take each reading again. Every script listed here is read-only. Each one reads the daemon database (`%LOCALAPPDATA%/nucleos/NucleOS/data/nucleos.db`, opened read-only) and, where noted, the heavy-work broker log (`~/.nucleos/heavy/log.jsonl`).

The tests for these scripts are in `scripts/metrics_tests/test_metrics_scripts.py`:

```
python scripts/metrics_tests/test_metrics_scripts.py
```

## Trees closed without the owner

Read the autonomy rate and the leaves' median initial context from the daemon: `GET /analytics/context-fit?days=N`, fields `criteria.autonomy` and `criteria.initial_context`; one tree's values are in `GET /trees/{id}/context-fit`. The scripts below remain for what the daemon does not report: the blocked and failed share, `--since` windows and the self-check A/B.

`scripts/tree_autonomy_rate.py` gives two numbers:

- **The rate:** tree jobs that ended in the window with no owner answer on any of their decisions, out of all tree jobs that ended. Answers from the driver and the shell count as the owner; `auto_default` and agent answers do not.
- **Blocked and failed nodes:** the nodes of those jobs that ended blocked or failed, out of all their nodes.

Baseline, before delivery:

| Window | Without intervention | Rate |
|---|---|---|
| 7 days | 10 of 22 | 0.45 |
| 30 days | 12 of 24 | 0.50 |

In the same baseline, 0 nodes ended blocked and 17 ended failed, out of 51.

Re-run it 7 days after delivery:

```
python scripts/tree_autonomy_rate.py --days 7
python scripts/tree_autonomy_rate.py --days 30
```

To measure exactly the week after delivery, use `--since <delivery time, ISO>` instead of `--days`. The last line of output is JSON. Record both readings next to the baseline above. The change worked if the 7-day rate is above 0.45 and the blocked+failed share is not above 17/51.

## Leaf self-check A/B

The leaf self-check is switched by the leaf self-check flag of the autonomy section in speed.yaml. When it is on, a leaf runs `cargo check --tests` through the heavy broker before it closes.

The offline replay left at least one class of reds inconclusive (n < 5), so the self-check is judged on a live A/B over 7 days. The criteria were registered before the A/B starts and are not changed afterwards:

1. **Gain:** G >= 3C.
   - G is the number of self-check reds the leaf fixed itself (a later green check from the same leaf), times 57 minutes.
   - C is the self-check wall time (broker queue wait plus run), plus the gate slowdown times the checks that overlapped a gate.
2. **False positives:** at most 1 in 8 treated leaves. A false positive is counted conservatively: a treated leaf whose last self-check was red and that did not close done.
3. **Latency:** the p90 of self-check wall time is at most 10 minutes, and exit 75 (broker timeout) is at most 10% of self-checks.
4. **Gate slowdown:** at most 5% per concurrent check, or not distinguishable from zero (the bootstrap 95% interval holds zero).

A criterion with fewer than 5 samples is inconclusive.

The arms are inferred from the heavy log:

- **Treated:** a leaf (agent `leaf-<node id>`) that ran a self-check.
- **Control:** any other leaf in the same window.

The leaf's outcome comes from the status of its work node in the daemon database.

Re-run it 7 days after the flag goes on:

```
python scripts/tree_autonomy_rate.py self-check-ab --days 7
python scripts/tree_autonomy_rate.py --days 7
```

The self-check-ab subcommand prints the four criteria, a review of the gate and a verdict (keep, off or inconclusive). It always exits 0, and its last line is JSON. It also takes `--log` and `--db` to read another broker log or database, and `--since` instead of `--days`. The gate review compares the window with the previous 7 days:

- the gate's mean broker slot wait (of the `scripts/gates.sh` runs);
- the gate red rate.

**Turn-off rule:** the self-check goes off if any of the following holds:

- the gate's mean slot wait rose more than 10%;
- reds per branch did not fall (the gate red rate is not lower);
- any criterion fails.

To turn it off, the owner sets the leaf self-check flag to false in speed.yaml. An inconclusive verdict extends the A/B by another 7 days.

### The review queries (q30/q31) and the broker log

The first measurement (2026-11-09) used two throwaway queries, `q30` and `q31`, that lived in a temp folder and were never kept. Their two readings are now part of `self-check-ab`, so nothing outside `scripts/` is needed:

- **q30, the gate's slot wait:** `review.mean_wait_slot_s` (wait_slot_s of the `scripts/gates.sh` runs in the broker log), this window against the previous 7 days.
- **q31, reds per branch:** `review.red_rate` (the share of gate runs that exited non-zero), same two windows. The rate is the broker-log proxy for reds per branch.

Both are read together with the heavy log, so the one command above is the whole 7-day review. Procedure:

1. Note the time the flag went on. Wait 7 days.
2. Run `python scripts/tree_autonomy_rate.py self-check-ab --since <that time, ISO>`. The output is the four criteria, the review line and the verdict.
3. `off`: set the flag to false. `keep`: leave it on. `inconclusive` (fewer than 5 samples in any class): extend the A/B by 7 days and run it again.

## Broker limits a leaf meets

- **At most 2 leaf checks in flight:** `heavy.py` counts brokers whose `--agent` starts with `leaf-` (NUCLEOS_HEAVY_CAP_MAX, default 2) so one target slot stays free for the gate. A third leaf waits for a place, then exits 75 with the message "nothing was compiled - try again". The leaf closes without the check and records that in its report.
- **Exit 75 and the Bash timeout:** the daemon sets `BASH_DEFAULT_TIMEOUT_MS=600000` and `BASH_MAX_TIMEOUT_MS=720000` for its child runs. With no `--wait-max` and no NUCLEOS_HEAVY_WAIT_MAX, `heavy.py` now ends its wait 30 s before the Bash default timeout (570 s) with exit 75, so the answer arrives before the Bash tool kills the call. Without that variable the wait is unbounded as before.
- **Exit 76:** the stall watchdog fires after 600 s without CPU, inside the 720 s Bash maximum, so its thread dump is written before the Bash tool could kill the call.

## Leaf initial context

The leaf prompt was trimmed so a leaf starts with less context. The measure is the context tokens at a leaf run's first usage report:

| Sample | Median | n |
|---|---|---|
| Before (leaf runs 2026-10-29 .. 2026-11-10) | 35 050 | 489 |
| First reading after (since 2026-11-11T06:00) | 38 075 | 34 |

The first reading after is +8.6%, on a small sample. Re-measure it from the daemon:

```
GET /analytics/context-fit?days=N
```

Read the field `criteria.initial_context`, which is `{leaves, median}`. `days` is a whole number from 1 to 365 (default 7).

- **What is counted:** one value per leaf node's context-fit card, the initial context of that node's first run. `leaves` is the number of cards that have a value, and `median` is null when there are none.
- **The window:** the cards computed in the last `days` days, not the runs that started then. A card is computed when its node closes. A later recompute (for a missing card or a newer rules version) moves it into the window of the recompute.

The table above came from `scripts/leaf_initial_context.py`, which counted every leaf run, bucketed by the run's creation time. Its figures are therefore not directly comparable with the endpoint's reading.

## Formatting before the gate (audit)

- **At `node_close`:** the daemon formats the Rust the node owns before the gate (`core/src/tree_job/autofmt.rs`, called from the tree driver). It skips the docs layer.
- **A red that is only formatting:** a red gate whose only failing steps are formatting is healed by the formatter, then re-gated. This covers `cargo fmt` for core and gofmt for the sidecars.
- **A blocked leaf:** a leaf blocked only on the formatter gets the same treatment.
- **Cap:** formatter runs per node are capped.
- **Prettier:** the gate (`scripts/gates.sh`) has no prettier step, so prettier is not run.

The module map and file-size checks have a fallback that needs no compile: `scripts/check_invariants.py`. It mirrors the Rust tests the_module_map_matches_the_files_on_disk and no_core_file_holds_more_code_than_its_ceiling, and `scripts/test-check-invariants.py` holds the fixture tests for that parity.

`scripts/fix_module_map.py` adds a row for every unmapped Rust file:

- a moved file's row follows it to the new path, keeping its description;
- a new file gets a TODO row;
- stale rows are reported, not deleted.

## Dev anomalies calibration

### Current rules (2026-12-16)

**The alert volume of these rules has not been measured.** `python scripts/dev_anomalies.py replay --since 30d` was not run after the last changes (the hook refused the command). It was tried again on 2026-12-22 from the audit leaf of the anomalies-finish tree, bare and through `heavy.py --agent leaf-...`; the autonomous tree hook refused both (script execution needs an approval nobody can give there), so no alert count exists. The owner must run it from an interactive session. The sccache hits/misses fields that build_drift and sccache_cold read were checked against `heavy.sccache_delta` and match. So whether they meet the target of about 1 alert/day, each recognisable as real, is unknown. Run it before building anything that pushes alerts.

- **Baseline:** the last 30 valid samples of the series that are at most 30 days old. Samples that judge Firing join it like any other, so a permanent regression speaks and then becomes the normal level.
- **Calibration thresholds** (on top of the spec's engine):
  - a drift must also clear 1.5x the series p90. The p90 is the lower percentile over n-1, so from 12 samples on the two earlier samples of a streak cannot set it. Series are heavy-tailed (p10 to p90 spans 10x) and the 10% dispersion floor does not see the tail.
  - build_drift and test_slow are Undecidable when the baseline median is below 30 s: `warm:` series with a median of 1 s gave ratios in the thousands.
- **Populations:** script runners (the gate) stay out of build_drift and test_slow; those two split `compiled` from `warm` and build_drift judges only runs that compiled; a test or file filter marks the series `filtered`.
- **Flaky:** a test name that passed only on retry twice in 7 d, or one command that went red and green on the same src_state. src_state is the tree id of the worktree content on disk, uncommitted edits included (`heavy_cache.source_state`), so both runs had the same sources. Red means at least one test failed (the row's failed-test count is above zero), green means tests ran and passed. A compile error, exit 75 or 76, a preemption, a broker error and a cached result are neither. One alert per command, under the 24 h silence and `ack`.
- **Contention:** hourly p50 of `wait_slot_s + wait_lock_s`, a row without them counting 0, plus a burst of exit 75 (at least 5 runs and 25% of the hour, and above twice the earlier rate). Consequence: waits in the token queue do not move the p50; they are seen only when they end in exit 75.
- **Stall:** any exit 76. A second one of the same command within 7 d is high priority and is said once even inside the 24 h silence, unless acked.
- Stall and flaky signals stop showing as Firing once their 7 d window holds no event.

### Earlier measurements (older rules, not current)

These replays of the real heavy log ran with rules that have since changed: they held firing samples out of the baseline, read the token-queue wait for contention and never alerted on the red/green pair. None of the figures describes the current detector.

- 2026-12-14: 124 alerts in 30 d before calibration, 23 after (16 test_slow, 3 build_drift, 3 contention, 1 stall). Adding the gate red-share, failed-node and free-disk signals left it at 23.
- 2026-12-15: 24 alerts in 30 d on 14 days (18 test_slow, 3 build_drift, 3 contention, 1 stall), before the 30 s median floor.
- The red/green pair gave 45 of the 124, counting any non-zero exit as red. The narrower definition of red above has not been replayed, so this is the signal most likely to push the volume over the target.

Open: test_slow on the full nextest series had medians that move 3x between weeks (the suite grew); per-test durations would separate that, and the spec leaves them out of v1. The gate red-share signal counts every gate outside the main checkout, including post-gate integration trees.
